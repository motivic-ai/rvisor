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

### Run 1

```text
running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              11559 ops/s     op p50=   80.4us  p99=   142.2us
  valkey SET      (64B, 1c, P=1, mem)                              10989 ops/s     op p50=   84.4us  p99=   155.4us
  rvisor DictGet  (64B, 1c, P=1, mem)                              12982 ops/s     op p50=   73.0us  p99=   133.3us
  valkey GET      (64B, 1c, P=1, mem)                              11537 ops/s     op p50=   82.3us  p99=   147.0us
  rvisor DictPut  (64B, 1c, P=64, mem)                            627001 ops/s     wave p50=   95.4us  p99=   173.2us
  valkey SET      (64B, 1c, P=64, mem)                            564965 ops/s     wave p50=  105.7us  p99=   174.2us
  rvisor DictGet  (64B, 1c, P=64, mem)                            662820 ops/s     wave p50=   90.0us  p99=   159.9us
  valkey GET      (64B, 1c, P=64, mem)                            600501 ops/s     wave p50=  100.8us  p99=   165.9us
  rvisor DictPut  (64B, 16c, P=1, mem)                            148901 ops/s     op p50=  112.3us  p99=   188.1us
  valkey SET      (64B, 16c, P=1, mem)                             30981 ops/s     op p50=  515.2us  p99=   578.7us
  rvisor DictGet  (64B, 16c, P=1, mem)                            147301 ops/s     op p50=  107.0us  p99=   154.1us
  valkey GET      (64B, 16c, P=1, mem)                             34479 ops/s     op p50=  455.5us  p99=   566.1us
  rvisor DictPut  (64B, 16c, P=16, mem)                           890631 ops/s     wave p50=  270.2us  p99=   571.1us
  valkey SET      (64B, 16c, P=16, mem)                           497150 ops/s     wave p50=  505.9us  p99=   605.0us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2063391 ops/s     wave p50=  116.9us  p99=   182.2us
  valkey GET      (64B, 16c, P=16, mem)                           508749 ops/s     wave p50=  494.6us  p99=   583.6us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12685 ops/s     op p50=   76.3us  p99=   135.5us
  valkey SET      (1024B, 1c, P=1, mem)                            11923 ops/s     op p50=   80.2us  p99=   132.0us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            12960 ops/s     op p50=   74.0us  p99=   124.2us
  valkey GET      (1024B, 1c, P=1, mem)                            12035 ops/s     op p50=   79.0us  p99=   133.2us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          582674 ops/s     wave p50=  105.7us  p99=   163.7us
  valkey SET      (1024B, 1c, P=64, mem)                          293167 ops/s     wave p50=  214.7us  p99=   350.9us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          627451 ops/s     wave p50=   97.5us  p99=   151.1us
  valkey GET      (1024B, 1c, P=64, mem)                          569231 ops/s     wave p50=  106.2us  p99=   203.6us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          144651 ops/s     op p50=  109.1us  p99=   160.8us
  valkey SET      (1024B, 16c, P=1, mem)                           32606 ops/s     op p50=  471.1us  p99=  1010.0us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          144806 ops/s     op p50=  108.3us  p99=   164.5us
  valkey GET      (1024B, 16c, P=1, mem)                           34962 ops/s     op p50=  451.9us  p99=   521.7us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         865153 ops/s     wave p50=  281.9us  p99=   574.1us
  valkey SET      (1024B, 16c, P=16, mem)                         477376 ops/s     wave p50=  526.2us  p99=   643.8us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2035520 ops/s     wave p50=  120.9us  p99=   162.1us
  valkey GET      (1024B, 16c, P=16, mem)                         455146 ops/s     wave p50=  547.7us  p99=   704.4us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                            731312 keys/s    batch p50=   83.9us  p99=   134.8us
  valkey MSET     (64B, 1c, B=64, mem)                            676399 keys/s    batch p50=   87.8us  p99=   169.9us
  rvisor DictGet  (64B, 1c, B=64, mem)                            767838 keys/s    batch p50=   78.5us  p99=   143.3us
  valkey MGET     (64B, 1c, B=64, mem)                            705161 keys/s    batch p50=   85.8us  p99=   132.8us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2421345 keys/s    batch p50=  151.6us  p99=  1804.5us
  valkey MSET     (64B, 16c, B=64, mem)                          1826155 keys/s    batch p50=  545.6us  p99=   695.3us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8171248 keys/s    batch p50=  118.8us  p99=   163.7us
  valkey MGET     (64B, 16c, B=64, mem)                          1895443 keys/s    batch p50=  528.7us  p99=   638.3us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          601792 keys/s    batch p50=   99.3us  p99=   188.3us
  valkey MSET     (1024B, 1c, B=64, mem)                          561209 keys/s    batch p50=  106.4us  p99=   196.8us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          649335 keys/s    batch p50=   93.3us  p99=   149.7us
  valkey MGET     (1024B, 1c, B=64, mem)                          561659 keys/s    batch p50=  107.1us  p99=   202.4us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        1959955 keys/s    batch p50=  207.2us  p99=  2228.2us
  valkey MSET     (1024B, 16c, B=64, mem)                        1310037 keys/s    batch p50=  760.8us  p99=   980.5us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        5586171 keys/s    batch p50=  177.1us  p99=   261.4us
  valkey MGET     (1024B, 16c, B=64, mem)                        1351661 keys/s    batch p50=  702.6us  p99=  1350.2us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    13258 ops/s     op p50=   72.3us  p99=   123.1us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     12382 ops/s     op p50=   76.6us  p99=   137.2us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      886 ops/s     op p50= 1112.4us  p99=  1502.4us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    11853 ops/s     op p50=   80.5us  p99=   138.0us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 886 ops/s     op p50= 1122.6us  p99=  1361.2us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  140760 ops/s     op p50=  111.4us  p99=   172.5us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    75964 ops/s     op p50=  142.2us  p99=   724.0us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    8311 ops/s     op p50= 1802.1us  p99=  2810.5us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   31990 ops/s     op p50=  481.8us  p99=   682.1us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               7312 ops/s     op p50= 1737.4us  p99=  5959.1us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 369797 keys/s    batch p50= 2317.7us  p99=  6037.9us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            446926 keys/s    batch p50= 1973.9us  p99=  8325.7us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 12508 ops/s     op p50=   75.7us  p99=   133.7us
  valkey INCRBY     (1c, P=1, mem)                                 11552 ops/s     op p50=   81.5us  p99=   157.9us
  rvisor CounterAdd (1c, P=64, mem)                               774250 ops/s     wave p50=   79.2us  p99=   132.9us
  valkey INCRBY     (1c, P=64, mem)                               646795 ops/s     wave p50=   93.6us  p99=   167.7us
  rvisor CounterAdd (16c, P=1, mem)                               250536 ops/s     op p50=   19.9us  p99=   148.0us
  valkey INCRBY     (16c, P=1, mem)                                30124 ops/s     op p50=  510.7us  p99=   787.8us
  rvisor CounterAdd (16c, P=16, mem)                             2040645 ops/s     wave p50=  117.8us  p99=   209.5us
  valkey INCRBY     (16c, P=16, mem)                              499251 ops/s     wave p50=  503.9us  p99=   604.0us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         798 ops/s     op p50= 1216.8us  p99=  1709.4us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    887 ops/s     op p50= 1111.9us  p99=  1326.7us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                       8775 ops/s     op p50= 1679.9us  p99=  5141.6us
  valkey INCRBY     (16c, P=1, appendfsync=always)                  6490 ops/s     op p50= 1728.8us  p99=  8942.8us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    158406 ops/s     wave p50= 1548.9us  p99=  1729.0us
  valkey INCRBY     (16c, P=16, appendfsync=always)               119949 ops/s     wave p50= 1696.4us  p99=  3464.2us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             12929 ops/s     op p50=   74.6us  p99=   126.7us
  valkey Lua EVAL bound (1c, P=1, mem)                             10455 ops/s     op p50=   91.5us  p99=   162.2us
  rvisor BoundedCounter (16c, P=1, mem)                           142420 ops/s     op p50=  111.1us  p99=   174.7us
  valkey Lua EVAL bound (16c, P=1, mem)                            28689 ops/s     op p50=  551.1us  p99=   684.6us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4086 cycles/s  cycle p50=  238.2us  p99=   365.3us
  rvisor Lock (1c, WAL buffered)                                    3959 cycles/s  cycle p50=  243.3us  p99=   371.4us
  rvisor Lock (1c, WAL fdatasync)                                    410 cycles/s  cycle p50= 2334.1us  p99=  3082.1us
  valkey Lock (1c, appendonly=no)                                   3623 cycles/s  cycle p50=  266.7us  p99=   403.7us
  valkey Lock (1c, appendfsync=always)                               449 cycles/s  cycle p50= 2182.5us  p99=  2586.6us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  46782 cycles/s  cycle p50=  335.8us  p99=   477.1us
  rvisor Lock (16c, WAL buffered)                                  40688 cycles/s  cycle p50=  366.3us  p99=   633.7us
  rvisor Lock (16c, WAL fdatasync)                                  4612 cycles/s  cycle p50= 3309.2us  p99=  5073.6us
  valkey Lock (16c, appendonly=no)                                 11116 cycles/s  cycle p50= 1419.6us  p99=  1642.2us
  valkey Lock (16c, appendfsync=always)                             3394 cycles/s  cycle p50= 4594.0us  p99=  6124.6us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        708865 msgs/s (   43.3 MiB/s)  batch p50=   85.1us  p99=   160.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 466611 msgs/s (   28.5 MiB/s)  batch p50=  133.2us  p99=   227.7us
  nats JS Memory pub  (bounded stream, pipelined)                 320173 msgs/s (   19.5 MiB/s)  batch p50=  183.8us  p99=   597.9us
  rvisor Ring append  (WAL buffered, durable=true)                651336 msgs/s (   39.8 MiB/s)  batch p50=   93.5us  p99=   169.7us
  nats JS File pub    (default sync=2m, buffered)                 220285 msgs/s (   13.4 MiB/s)  batch p50=  276.9us  p99=   492.2us
  rvisor Ring append  (WAL fdatasync, durable=true)                46517 msgs/s (    2.8 MiB/s)  batch p50= 1301.6us  p99=  1675.6us
  nats JS File pub    (sync_interval=always fsync)                   972 msgs/s (    0.1 MiB/s)  batch p50=64935.8us  p99= 65136.9us
  rvisor Ring fetch   (mem, durable=false)                        793593 msgs/s (   48.4 MiB/s)  batch p50=   76.0us  p99=   143.1us
  nats JS Memory pull (ack_policy=none)                           327420 msgs/s (   20.0 MiB/s)  batch p50=  186.6us  p99=   432.4us
  rvisor Ring fetch   (WAL buffered)                              794750 msgs/s (   48.5 MiB/s)  batch p50=   75.2us  p99=   128.8us
  nats JS File pull   (default sync=2m)                           304116 msgs/s (   18.6 MiB/s)  batch p50=  200.4us  p99=   359.7us
  rvisor Ring fetch   (WAL fdatasync)                             642662 msgs/s (   39.2 MiB/s)  batch p50=   91.8us  p99=   155.5us
  nats JS File pull   (sync_interval=always)                      251641 msgs/s (   15.4 MiB/s)  batch p50=  214.8us  p99=   224.8us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2645770 msgs/s (  161.5 MiB/s)  batch p50=   87.4us  p99=   155.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                1478525 msgs/s (   90.2 MiB/s)  batch p50=  168.7us  p99=   301.4us
  nats JS Memory pub  (bounded stream, pipelined)                 586840 msgs/s (   35.8 MiB/s)  batch p50=  364.6us  p99=  1201.9us
  rvisor Ring append  (WAL buffered, durable=true)               2102816 msgs/s (  128.3 MiB/s)  batch p50=  108.7us  p99=   322.6us
  nats JS File pub    (default sync=2m, buffered)                 367659 msgs/s (   22.4 MiB/s)  batch p50=  660.7us  p99=  1252.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               213302 msgs/s (   13.0 MiB/s)  batch p50= 1195.2us  p99=  1267.6us
  nats JS File pub    (sync_interval=always fsync)                   939 msgs/s (    0.1 MiB/s)  batch p50=263971.5us  p99=263971.5us
  rvisor Ring fetch   (mem, durable=false)                       2961250 msgs/s (  180.7 MiB/s)  batch p50=   82.8us  p99=   104.0us
  nats JS Memory pull (ack_policy=none)                           771911 msgs/s (   47.1 MiB/s)  batch p50=  319.0us  p99=   520.5us
  rvisor Ring fetch   (WAL buffered)                             2773890 msgs/s (  169.3 MiB/s)  batch p50=   86.8us  p99=   129.7us
  nats JS File pull   (default sync=2m)                           672044 msgs/s (   41.0 MiB/s)  batch p50=  341.8us  p99=   788.0us
  rvisor Ring fetch   (WAL fdatasync)                            2731286 msgs/s (  166.7 MiB/s)  batch p50=   86.5us  p99=   123.4us
  nats JS File pull   (sync_interval=always)                      648930 msgs/s (   39.6 MiB/s)  batch p50=  326.6us  p99=   326.6us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5987027 msgs/s (  365.4 MiB/s)  batch p50=  132.7us  p99=   404.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                2806782 msgs/s (  171.3 MiB/s)  batch p50=  326.3us  p99=   391.9us
  nats JS Memory pub  (bounded stream, pipelined)                 894107 msgs/s (   54.6 MiB/s)  batch p50=  925.2us  p99=  1803.1us
  rvisor Ring append  (WAL buffered, durable=true)               5969960 msgs/s (  364.4 MiB/s)  batch p50=  153.1us  p99=   219.0us
  nats JS File pub    (default sync=2m, buffered)                 472592 msgs/s (   28.8 MiB/s)  batch p50= 2104.5us  p99=  2540.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               684825 msgs/s (   41.8 MiB/s)  batch p50= 1470.7us  p99=  1680.3us
  nats JS File pub    (sync_interval=always fsync)                   895 msgs/s (    0.1 MiB/s)  batch p50=1143847.1us  p99=1143847.1us
  rvisor Ring fetch   (mem, durable=false)                       7861012 msgs/s (  479.8 MiB/s)  batch p50=  114.4us  p99=   138.2us
  nats JS Memory pull (ack_policy=none)                          1604120 msgs/s (   97.9 MiB/s)  batch p50=  571.2us  p99=  1003.9us
  rvisor Ring fetch   (WAL buffered)                             7489298 msgs/s (  457.1 MiB/s)  batch p50=  121.1us  p99=   161.5us
  nats JS File pull   (default sync=2m)                          1188177 msgs/s (   72.5 MiB/s)  batch p50=  694.6us  p99=   999.8us
  rvisor Ring fetch   (WAL fdatasync)                            7971196 msgs/s (  486.5 MiB/s)  batch p50=  114.0us  p99=   189.7us
  nats JS File pull   (sync_interval=always)                      637447 msgs/s (   38.9 MiB/s)  batch p50= 1606.2us  p99=  1606.2us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        665714 msgs/s (  162.5 MiB/s)  batch p50=   90.4us  p99=   174.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 481710 msgs/s (  117.6 MiB/s)  batch p50=  137.8us  p99=   188.6us
  nats JS Memory pub  (bounded stream, pipelined)                 303722 msgs/s (   74.2 MiB/s)  batch p50=  191.3us  p99=   581.7us
  rvisor Ring append  (WAL buffered, durable=true)                576823 msgs/s (  140.8 MiB/s)  batch p50=  105.9us  p99=   168.2us
  nats JS File pub    (default sync=2m, buffered)                 208125 msgs/s (   50.8 MiB/s)  batch p50=  286.0us  p99=   676.2us
  rvisor Ring append  (WAL fdatasync, durable=true)                48290 msgs/s (   11.8 MiB/s)  batch p50= 1312.2us  p99=  1429.6us
  nats JS File pub    (sync_interval=always fsync)                   868 msgs/s (    0.2 MiB/s)  batch p50=72442.9us  p99= 74659.7us
  rvisor Ring fetch   (mem, durable=false)                        643056 msgs/s (  157.0 MiB/s)  batch p50=   83.2us  p99=   180.5us
  nats JS Memory pull (ack_policy=none)                           294632 msgs/s (   71.9 MiB/s)  batch p50=  203.4us  p99=   458.4us
  rvisor Ring fetch   (WAL buffered)                              772557 msgs/s (  188.6 MiB/s)  batch p50=   78.2us  p99=   116.0us
  nats JS File pull   (default sync=2m)                           264685 msgs/s (   64.6 MiB/s)  batch p50=  223.1us  p99=   429.3us
  rvisor Ring fetch   (WAL fdatasync)                             781778 msgs/s (  190.9 MiB/s)  batch p50=   79.5us  p99=    89.3us
  nats JS File pull   (sync_interval=always)                      239105 msgs/s (   58.4 MiB/s)  batch p50=  213.3us  p99=   225.1us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1868919 msgs/s (  456.3 MiB/s)  batch p50=  126.0us  p99=   268.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                1301521 msgs/s (  317.8 MiB/s)  batch p50=  187.2us  p99=   313.1us
  nats JS Memory pub  (bounded stream, pipelined)                 511067 msgs/s (  124.8 MiB/s)  batch p50=  424.7us  p99=  1431.1us
  rvisor Ring append  (WAL buffered, durable=true)               1244855 msgs/s (  303.9 MiB/s)  batch p50=  189.7us  p99=   453.9us
  nats JS File pub    (default sync=2m, buffered)                 331230 msgs/s (   80.9 MiB/s)  batch p50=  714.3us  p99=  1566.1us
  rvisor Ring append  (WAL fdatasync, durable=true)                47690 msgs/s (   11.6 MiB/s)  batch p50= 1527.3us  p99= 34053.4us
  nats JS File pub    (sync_interval=always fsync)                   887 msgs/s (    0.2 MiB/s)  batch p50=287687.5us  p99=287687.5us
  rvisor Ring fetch   (mem, durable=false)                       2394715 msgs/s (  584.6 MiB/s)  batch p50=   99.0us  p99=   154.7us
  nats JS Memory pull (ack_policy=none)                           650505 msgs/s (  158.8 MiB/s)  batch p50=  376.0us  p99=   616.1us
  rvisor Ring fetch   (WAL buffered)                             2268365 msgs/s (  553.8 MiB/s)  batch p50=   98.4us  p99=   213.9us
  nats JS File pull   (default sync=2m)                           528335 msgs/s (  129.0 MiB/s)  batch p50=  398.6us  p99=   876.8us
  rvisor Ring fetch   (WAL fdatasync)                            2258126 msgs/s (  551.3 MiB/s)  batch p50=  101.0us  p99=   142.6us
  nats JS File pull   (sync_interval=always)                      325092 msgs/s (   79.4 MiB/s)  batch p50=  637.4us  p99=   637.4us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4064511 msgs/s (  992.3 MiB/s)  batch p50=  225.6us  p99=   509.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                2601482 msgs/s (  635.1 MiB/s)  batch p50=  380.3us  p99=   485.1us
  nats JS Memory pub  (bounded stream, pipelined)                 863241 msgs/s (  210.8 MiB/s)  batch p50=  963.3us  p99=  1892.8us
  rvisor Ring append  (WAL buffered, durable=true)               1936046 msgs/s (  472.7 MiB/s)  batch p50=  460.8us  p99=   629.1us
  nats JS File pub    (default sync=2m, buffered)                 406760 msgs/s (   99.3 MiB/s)  batch p50= 2285.9us  p99=  3209.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               508873 msgs/s (  124.2 MiB/s)  batch p50= 1944.7us  p99=  2604.6us
  nats JS File pub    (sync_interval=always fsync)                   912 msgs/s (    0.2 MiB/s)  batch p50=1122898.7us  p99=1122898.7us
  rvisor Ring fetch   (mem, durable=false)                       6083153 msgs/s ( 1485.1 MiB/s)  batch p50=  136.2us  p99=   175.4us
  nats JS Memory pull (ack_policy=none)                          1161778 msgs/s (  283.6 MiB/s)  batch p50=  757.0us  p99=  1636.5us
  rvisor Ring fetch   (WAL buffered)                             5877923 msgs/s ( 1435.0 MiB/s)  batch p50=  138.8us  p99=   221.9us
  nats JS File pull   (default sync=2m)                           898751 msgs/s (  219.4 MiB/s)  batch p50=  818.7us  p99=  1445.1us
  rvisor Ring fetch   (WAL fdatasync)                            5386259 msgs/s ( 1315.0 MiB/s)  batch p50=  167.7us  p99=   349.0us
  nats JS File pull   (sync_interval=always)                      587930 msgs/s (  143.5 MiB/s)  batch p50= 1741.4us  p99=  1741.4us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        505010 msgs/s (  493.2 MiB/s)  batch p50=  120.2us  p99=   195.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 410521 msgs/s (  400.9 MiB/s)  batch p50=  153.8us  p99=   256.2us
  nats JS Memory pub  (bounded stream, pipelined)                 217792 msgs/s (  212.7 MiB/s)  batch p50=  251.8us  p99=   937.4us
  rvisor Ring append  (WAL buffered, durable=true)                335674 msgs/s (  327.8 MiB/s)  batch p50=  175.6us  p99=   325.4us
  nats JS File pub    (default sync=2m, buffered)                 160004 msgs/s (  156.3 MiB/s)  batch p50=  367.1us  p99=   774.3us
  rvisor Ring append  (WAL fdatasync, durable=true)                44469 msgs/s (   43.4 MiB/s)  batch p50= 1433.2us  p99=  1624.6us
  nats JS File pub    (sync_interval=always fsync)                   955 msgs/s (    0.9 MiB/s)  batch p50=64894.8us  p99= 66552.9us
  rvisor Ring fetch   (mem, durable=false)                        583285 msgs/s (  569.6 MiB/s)  batch p50=  103.3us  p99=   186.3us
  nats JS Memory pull (ack_policy=none)                           244040 msgs/s (  238.3 MiB/s)  batch p50=  253.5us  p99=   462.0us
  rvisor Ring fetch   (WAL buffered)                              599727 msgs/s (  585.7 MiB/s)  batch p50=   96.9us  p99=   187.5us
  nats JS File pull   (default sync=2m)                           199886 msgs/s (  195.2 MiB/s)  batch p50=  267.7us  p99=  1031.7us
  rvisor Ring fetch   (WAL fdatasync)                             591982 msgs/s (  578.1 MiB/s)  batch p50=   98.9us  p99=   148.1us
  nats JS File pull   (sync_interval=always)                      135634 msgs/s (  132.5 MiB/s)  batch p50=  385.0us  p99=   560.3us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1186479 msgs/s ( 1158.7 MiB/s)  batch p50=  200.1us  p99=   448.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                1000934 msgs/s (  977.5 MiB/s)  batch p50=  222.8us  p99=   590.1us
  nats JS Memory pub  (bounded stream, pipelined)                 395552 msgs/s (  386.3 MiB/s)  batch p50=  553.6us  p99=  1376.0us
  rvisor Ring append  (WAL buffered, durable=true)                531222 msgs/s (  518.8 MiB/s)  batch p50=  466.5us  p99=   847.4us
  nats JS File pub    (default sync=2m, buffered)                 240460 msgs/s (  234.8 MiB/s)  batch p50=  937.7us  p99=  1902.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               138323 msgs/s (  135.1 MiB/s)  batch p50= 1863.3us  p99=  2262.8us
  nats JS File pub    (sync_interval=always fsync)                   794 msgs/s (    0.8 MiB/s)  batch p50=319169.4us  p99=319169.4us
  rvisor Ring fetch   (mem, durable=false)                       1589621 msgs/s ( 1552.4 MiB/s)  batch p50=  134.7us  p99=   424.6us
  nats JS Memory pull (ack_policy=none)                           487657 msgs/s (  476.2 MiB/s)  batch p50=  475.3us  p99=  1466.3us
  rvisor Ring fetch   (WAL buffered)                             1315064 msgs/s ( 1284.2 MiB/s)  batch p50=  146.1us  p99=   473.6us
  nats JS File pull   (default sync=2m)                           373344 msgs/s (  364.6 MiB/s)  batch p50=  491.6us  p99=  3116.9us
  rvisor Ring fetch   (WAL fdatasync)                            1267333 msgs/s ( 1237.6 MiB/s)  batch p50=  168.5us  p99=   442.6us
  nats JS File pull   (sync_interval=always)                      250125 msgs/s (  244.3 MiB/s)  batch p50=  568.8us  p99=   568.8us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1618845 msgs/s ( 1580.9 MiB/s)  batch p50=  563.9us  p99=   886.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1979087 msgs/s ( 1932.7 MiB/s)  batch p50=  497.8us  p99=   529.3us
  nats JS Memory pub  (bounded stream, pipelined)                 613419 msgs/s (  599.0 MiB/s)  batch p50= 1568.7us  p99=  2566.0us
  rvisor Ring append  (WAL buffered, durable=true)                685394 msgs/s (  669.3 MiB/s)  batch p50= 1427.3us  p99=  1754.3us
  nats JS File pub    (default sync=2m, buffered)                 356040 msgs/s (  347.7 MiB/s)  batch p50= 2679.7us  p99=  3448.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               245585 msgs/s (  239.8 MiB/s)  batch p50= 4105.9us  p99=  4771.0us
  nats JS File pub    (sync_interval=always fsync)                   563 msgs/s (    0.6 MiB/s)  batch p50=1817686.3us  p99=1817686.3us
  rvisor Ring fetch   (mem, durable=false)                       2678804 msgs/s ( 2616.0 MiB/s)  batch p50=  320.5us  p99=   349.7us
  nats JS Memory pull (ack_policy=none)                           913104 msgs/s (  891.7 MiB/s)  batch p50=  944.5us  p99=  1519.2us
  rvisor Ring fetch   (WAL buffered)                             2082318 msgs/s ( 2033.5 MiB/s)  batch p50=  326.8us  p99=   527.7us
  nats JS File pull   (default sync=2m)                           559398 msgs/s (  546.3 MiB/s)  batch p50= 1305.4us  p99=  3384.4us
  rvisor Ring fetch   (WAL fdatasync)                            2650105 msgs/s ( 2588.0 MiB/s)  batch p50=  315.3us  p99=   461.3us
  nats JS File pull   (sync_interval=always)                      233617 msgs/s (  228.1 MiB/s)  batch p50= 4382.7us  p99=  4382.7us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        232153 msgs/s (  906.8 MiB/s)  batch p50=  246.6us  p99=   447.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 204948 msgs/s (  800.6 MiB/s)  batch p50=  307.3us  p99=   428.6us
  nats JS Memory pub  (bounded stream, pipelined)                 110279 msgs/s (  430.8 MiB/s)  batch p50=  509.7us  p99=  1468.6us
  rvisor Ring append  (WAL buffered, durable=true)                161453 msgs/s (  630.7 MiB/s)  batch p50=  368.1us  p99=   560.7us
  nats JS File pub    (default sync=2m, buffered)                  95035 msgs/s (  371.2 MiB/s)  batch p50=  631.5us  p99=  1540.4us
  rvisor Ring append  (WAL fdatasync, durable=true)                17889 msgs/s (   69.9 MiB/s)  batch p50= 3334.8us  p99=  5604.3us
  nats JS File pub    (sync_interval=always fsync)                   468 msgs/s (    1.8 MiB/s)  batch p50=130287.5us  p99=136835.2us
  rvisor Ring fetch   (mem, durable=false)                        313984 msgs/s ( 1226.5 MiB/s)  batch p50=  191.8us  p99=   364.8us
  nats JS Memory pull (ack_policy=none)                           140786 msgs/s (  549.9 MiB/s)  batch p50=  422.9us  p99=   800.7us
  rvisor Ring fetch   (WAL buffered)                              351276 msgs/s ( 1372.2 MiB/s)  batch p50=  164.7us  p99=   425.7us
  nats JS File pull   (default sync=2m)                           102089 msgs/s (  398.8 MiB/s)  batch p50=  495.7us  p99=  2777.7us
  rvisor Ring fetch   (WAL fdatasync)                             204706 msgs/s (  799.6 MiB/s)  batch p50=  186.9us  p99=   497.2us
  nats JS File pull   (sync_interval=always)                       75689 msgs/s (  295.7 MiB/s)  batch p50=  520.7us  p99=   554.1us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        367624 msgs/s ( 1436.0 MiB/s)  batch p50=  681.8us  p99=   973.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 398772 msgs/s ( 1557.7 MiB/s)  batch p50=  584.5us  p99=   879.2us
  nats JS Memory pub  (bounded stream, pipelined)                 160840 msgs/s (  628.3 MiB/s)  batch p50= 1500.1us  p99=  2613.6us
  rvisor Ring append  (WAL buffered, durable=true)                190446 msgs/s (  743.9 MiB/s)  batch p50= 1298.6us  p99=  1658.3us
  nats JS File pub    (default sync=2m, buffered)                 118171 msgs/s (  461.6 MiB/s)  batch p50= 1972.1us  p99=  3504.0us
  rvisor Ring append  (WAL fdatasync, durable=true)                34491 msgs/s (  134.7 MiB/s)  batch p50= 7076.2us  p99= 10012.7us
  nats JS File pub    (sync_interval=always fsync)                   670 msgs/s (    2.6 MiB/s)  batch p50=368754.7us  p99=368754.7us
  rvisor Ring fetch   (mem, durable=false)                        404272 msgs/s ( 1579.2 MiB/s)  batch p50=  527.5us  p99=  1036.2us
  nats JS Memory pull (ack_policy=none)                           213261 msgs/s (  833.1 MiB/s)  batch p50= 1009.7us  p99=  1672.2us
  rvisor Ring fetch   (WAL buffered)                              411476 msgs/s ( 1607.3 MiB/s)  batch p50=  520.8us  p99=  1093.4us
  nats JS File pull   (default sync=2m)                           175131 msgs/s (  684.1 MiB/s)  batch p50= 1118.5us  p99=  2681.6us
  rvisor Ring fetch   (WAL fdatasync)                             500664 msgs/s ( 1955.7 MiB/s)  batch p50=  470.5us  p99=   630.7us
  nats JS File pull   (sync_interval=always)                      150316 msgs/s (  587.2 MiB/s)  batch p50=  706.9us  p99=   706.9us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        447158 msgs/s ( 1746.7 MiB/s)  batch p50= 2000.4us  p99=  2037.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                1050870 msgs/s ( 4105.0 MiB/s)  batch p50=  784.1us  p99=  1039.7us
  nats JS Memory pub  (bounded stream, pipelined)                 212808 msgs/s (  831.3 MiB/s)  batch p50= 4326.1us  p99=  5607.7us
  rvisor Ring append  (WAL buffered, durable=true)                163756 msgs/s (  639.7 MiB/s)  batch p50= 6133.8us  p99=  6492.6us
  nats JS File pub    (default sync=2m, buffered)                 182266 msgs/s (  712.0 MiB/s)  batch p50= 5664.8us  p99=  6033.6us
  rvisor Ring append  (WAL fdatasync, durable=true)                83749 msgs/s (  327.1 MiB/s)  batch p50=11986.4us  p99= 14202.8us
  nats JS File pub    (sync_interval=always fsync)                   773 msgs/s (    3.0 MiB/s)  batch p50=1324945.4us  p99=1324945.4us
  rvisor Ring fetch   (mem, durable=false)                        650228 msgs/s ( 2540.0 MiB/s)  batch p50= 1015.1us  p99=  1277.1us
  nats JS Memory pull (ack_policy=none)                           403484 msgs/s ( 1576.1 MiB/s)  batch p50= 2289.0us  p99=  3372.5us
  rvisor Ring fetch   (WAL buffered)                              515983 msgs/s ( 2015.6 MiB/s)  batch p50= 1201.3us  p99=  2058.8us
  nats JS File pull   (default sync=2m)                           339946 msgs/s ( 1327.9 MiB/s)  batch p50= 2502.3us  p99=  3511.7us
  rvisor Ring fetch   (WAL fdatasync)                             861734 msgs/s ( 3366.1 MiB/s)  batch p50=  950.4us  p99=  2244.0us
  nats JS File pull   (sync_interval=always)                      148156 msgs/s (  578.7 MiB/s)  batch p50= 6911.2us  p99=  6911.2us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                17692836 msgs/s ( 1079.9 MiB/s)  wave p50=  410.8us  p99=  1055.6us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2260584 msgs/s ( 2207.6 MiB/s)  wave p50=  524.1us  p99=  2195.2us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   339950 msgs/s | put=   711568 (p50=  87.5us) | consume=   650931 (p50=  87.0us, p99=  129.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   227924 msgs/s | put=   724817 (p50=  86.4us) | consume=   332473 (p50= 177.5us, p99=  290.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   156417 msgs/s | put=   303858 (p50= 197.3us) | consume=   322356 (p50= 193.1us, p99=  288.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   101002 msgs/s | put=   296824 (p50= 195.0us) | consume=   153097 (p50= 393.2us, p99=  894.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   426231 msgs/s | put=   762293 (p50=  80.6us) | consume=   966823 (p50= 191.0us, p99= 3486.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   145865 msgs/s | put=   299229 (p50= 192.6us) | consume=   284598 (p50= 826.4us, p99= 2053.7us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  1010191 msgs/s | put=  2725623 (p50=  89.0us) | consume=  1605077 (p50=  94.8us, p99=  195.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   711525 msgs/s | put=  2835493 (p50=  86.7us) | consume=   949885 (p50= 193.8us, p99=  321.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   315534 msgs/s | put=   556598 (p50= 371.9us) | consume=   728546 (p50= 326.9us, p99=  515.9us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   207867 msgs/s | put=   571095 (p50= 358.3us) | consume=   326824 (p50= 711.1us, p99= 1714.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1124429 msgs/s | put=  2879536 (p50=  83.9us) | consume=  1844808 (p50= 264.1us, p99= 4552.9us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   215969 msgs/s | put=   563965 (p50= 389.6us) | consume=   350001 (p50=2626.1us, p99= 5497.2us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   280108 msgs/s | put=   596402 (p50=  99.6us) | consume=   528170 (p50= 104.5us, p99=  203.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   209783 msgs/s | put=   623498 (p50=  94.3us) | consume=   316159 (p50= 179.0us, p99=  306.2us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   112433 msgs/s | put=   217578 (p50= 267.2us) | consume=   232658 (p50= 268.7us, p99=  525.6us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    85631 msgs/s | put=   233335 (p50= 241.1us) | consume=   135276 (p50= 444.3us, p99=  912.3us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   359442 msgs/s | put=   627743 (p50=  96.0us) | consume=   840986 (p50= 231.4us, p99= 1928.6us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   118487 msgs/s | put=   206970 (p50= 263.5us) | consume=   277152 (p50= 815.5us, p99= 1853.5us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   898310 msgs/s | put=  2058943 (p50= 120.2us) | consume=  1593586 (p50= 131.9us, p99=  177.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   660167 msgs/s | put=  2034617 (p50= 116.9us) | consume=   977255 (p50= 237.5us, p99=  288.9us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   199199 msgs/s | put=   360532 (p50= 621.6us) | consume=   445151 (p50= 529.6us, p99= 1002.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   157360 msgs/s | put=   375277 (p50= 546.6us) | consume=   270991 (p50= 838.6us, p99= 1440.7us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   620877 msgs/s | put=  1702114 (p50= 121.0us) | consume=   977402 (p50= 394.7us, p99= 5230.8us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   174365 msgs/s | put=   338737 (p50= 655.8us) | consume=   359331 (p50=2611.0us, p99= 4441.9us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 52.66s
```

### Run 2

```text
running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              11920 ops/s     op p50=   84.1us  p99=   144.7us
  valkey SET      (64B, 1c, P=1, mem)                              11291 ops/s     op p50=   85.2us  p99=   143.7us
  rvisor DictGet  (64B, 1c, P=1, mem)                              13015 ops/s     op p50=   73.3us  p99=   123.8us
  valkey GET      (64B, 1c, P=1, mem)                              11727 ops/s     op p50=   80.8us  p99=   139.4us
  rvisor DictPut  (64B, 1c, P=64, mem)                            659577 ops/s     wave p50=   92.4us  p99=   151.1us
  valkey SET      (64B, 1c, P=64, mem)                            591777 ops/s     wave p50=  102.3us  p99=   172.1us
  rvisor DictGet  (64B, 1c, P=64, mem)                            691067 ops/s     wave p50=   87.9us  p99=   153.1us
  valkey GET      (64B, 1c, P=64, mem)                            629222 ops/s     wave p50=   97.3us  p99=   156.3us
  rvisor DictPut  (64B, 16c, P=1, mem)                            139212 ops/s     op p50=  112.4us  p99=   170.9us
  valkey SET      (64B, 16c, P=1, mem)                             32814 ops/s     op p50=  477.1us  p99=   564.0us
  rvisor DictGet  (64B, 16c, P=1, mem)                            144097 ops/s     op p50=  109.1us  p99=   160.2us
  valkey GET      (64B, 16c, P=1, mem)                             34046 ops/s     op p50=  466.5us  p99=   534.7us
  rvisor DictPut  (64B, 16c, P=16, mem)                           852609 ops/s     wave p50=  284.6us  p99=   582.0us
  valkey SET      (64B, 16c, P=16, mem)                           410577 ops/s     wave p50=  570.1us  p99=   912.7us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2069783 ops/s     wave p50=  118.0us  p99=   184.0us
  valkey GET      (64B, 16c, P=16, mem)                           488319 ops/s     wave p50=  515.2us  p99=   615.0us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12732 ops/s     op p50=   75.6us  p99=   126.2us
  valkey SET      (1024B, 1c, P=1, mem)                            10153 ops/s     op p50=   91.3us  p99=   160.5us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            30939 ops/s     op p50=   19.8us  p99=   140.3us
  valkey GET      (1024B, 1c, P=1, mem)                            26300 ops/s     op p50=   22.5us  p99=   154.1us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          952369 ops/s     wave p50=   62.7us  p99=   118.8us
  valkey SET      (1024B, 1c, P=64, mem)                          240757 ops/s     wave p50=  271.4us  p99=   444.9us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          487371 ops/s     wave p50=  125.8us  p99=   239.3us
  valkey GET      (1024B, 1c, P=64, mem)                          394557 ops/s     wave p50=  154.0us  p99=   275.2us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          308543 ops/s     op p50=   32.6us  p99=   159.9us
  valkey SET      (1024B, 16c, P=1, mem)                           35021 ops/s     op p50=  419.4us  p99=   889.3us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          180392 ops/s     op p50=   22.4us  p99=   140.1us
  valkey GET      (1024B, 16c, P=1, mem)                           28144 ops/s     op p50=  558.2us  p99=   783.2us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         645653 ops/s     wave p50=  374.8us  p99=   753.8us
  valkey SET      (1024B, 16c, P=16, mem)                         402429 ops/s     wave p50=  617.3us  p99=   834.2us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        1907519 ops/s     wave p50=  128.0us  p99=   199.7us
  valkey GET      (1024B, 16c, P=16, mem)                         421978 ops/s     wave p50=  584.3us  p99=   856.6us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                            618172 keys/s    batch p50=   97.2us  p99=   172.3us
  valkey MSET     (64B, 1c, B=64, mem)                            597495 keys/s    batch p50=   97.2us  p99=   257.5us
  rvisor DictGet  (64B, 1c, B=64, mem)                            672201 keys/s    batch p50=   91.1us  p99=   151.3us
  valkey MGET     (64B, 1c, B=64, mem)                            589368 keys/s    batch p50=  103.9us  p99=   167.2us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2135382 keys/s    batch p50=  158.2us  p99=  2363.7us
  valkey MSET     (64B, 16c, B=64, mem)                          1764381 keys/s    batch p50=  566.2us  p99=   712.8us
  rvisor DictGet  (64B, 16c, B=64, mem)                          7858569 keys/s    batch p50=  124.5us  p99=   188.5us
  valkey MGET     (64B, 16c, B=64, mem)                          1799216 keys/s    batch p50=  556.3us  p99=   687.0us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          554325 keys/s    batch p50=  107.0us  p99=   191.6us
  valkey MSET     (1024B, 1c, B=64, mem)                          534931 keys/s    batch p50=  117.1us  p99=   230.2us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          607392 keys/s    batch p50=   99.8us  p99=   165.6us
  valkey MGET     (1024B, 1c, B=64, mem)                          567412 keys/s    batch p50=  103.6us  p99=   207.9us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        1523715 keys/s    batch p50=  291.9us  p99=  2861.7us
  valkey MSET     (1024B, 16c, B=64, mem)                        1047581 keys/s    batch p50=  928.0us  p99=  1587.0us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        5372014 keys/s    batch p50=  182.7us  p99=   284.1us
  valkey MGET     (1024B, 16c, B=64, mem)                         980458 keys/s    batch p50=  997.4us  p99=  2495.2us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    13013 ops/s     op p50=   76.3us  p99=   139.7us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     11781 ops/s     op p50=   81.6us  p99=   140.6us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      755 ops/s     op p50= 1260.7us  p99=  2054.0us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    11742 ops/s     op p50=   80.1us  p99=   154.7us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 882 ops/s     op p50= 1124.6us  p99=  1311.9us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  142143 ops/s     op p50=  110.1us  p99=   165.2us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    76263 ops/s     op p50=  141.7us  p99=   737.6us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    9095 ops/s     op p50= 1637.8us  p99=  2494.1us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   33381 ops/s     op p50=  468.6us  p99=   554.3us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               9732 ops/s     op p50= 1532.4us  p99=  2758.3us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 492664 keys/s    batch p50= 1817.0us  p99=  3490.8us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            461022 keys/s    batch p50= 2062.1us  p99=  3898.1us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 12820 ops/s     op p50=   74.8us  p99=   143.6us
  valkey INCRBY     (1c, P=1, mem)                                 11947 ops/s     op p50=   79.3us  p99=   140.0us
  rvisor CounterAdd (1c, P=64, mem)                               733121 ops/s     wave p50=   84.6us  p99=   128.6us
  valkey INCRBY     (1c, P=64, mem)                               649113 ops/s     wave p50=   94.3us  p99=   158.7us
  rvisor CounterAdd (16c, P=1, mem)                               144459 ops/s     op p50=  108.5us  p99=   163.2us
  valkey INCRBY     (16c, P=1, mem)                                35193 ops/s     op p50=  449.8us  p99=   524.1us
  rvisor CounterAdd (16c, P=16, mem)                             2157299 ops/s     wave p50=  111.1us  p99=   179.1us
  valkey INCRBY     (16c, P=16, mem)                              507084 ops/s     wave p50=  497.2us  p99=   577.5us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         839 ops/s     op p50= 1123.0us  p99=  2930.4us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    944 ops/s     op p50= 1065.2us  p99=  1281.1us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      10453 ops/s     op p50= 1450.7us  p99=  2266.2us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 10318 ops/s     op p50= 1406.2us  p99=  2659.8us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    133103 ops/s     wave p50= 1688.7us  p99=  1948.4us
  valkey INCRBY     (16c, P=16, appendfsync=always)               113732 ops/s     wave p50= 1654.5us  p99=  3459.3us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             13164 ops/s     op p50=   72.7us  p99=   133.4us
  valkey Lua EVAL bound (1c, P=1, mem)                             10910 ops/s     op p50=   87.7us  p99=   150.5us
  rvisor BoundedCounter (16c, P=1, mem)                           147510 ops/s     op p50=  107.0us  p99=   147.9us
  valkey Lua EVAL bound (16c, P=1, mem)                            32398 ops/s     op p50=  487.7us  p99=   571.1us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4379 cycles/s  cycle p50=  221.0us  p99=   329.1us
  rvisor Lock (1c, WAL buffered)                                    4124 cycles/s  cycle p50=  233.9us  p99=   350.1us
  rvisor Lock (1c, WAL fdatasync)                                    428 cycles/s  cycle p50= 2293.8us  p99=  2686.2us
  valkey Lock (1c, appendonly=no)                                   3814 cycles/s  cycle p50=  252.2us  p99=   365.2us
  valkey Lock (1c, appendfsync=always)                               440 cycles/s  cycle p50= 2262.3us  p99=  2598.4us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  46797 cycles/s  cycle p50=  333.8us  p99=   460.6us
  rvisor Lock (16c, WAL buffered)                                  41083 cycles/s  cycle p50=  365.9us  p99=   619.2us
  rvisor Lock (16c, WAL fdatasync)                                  4891 cycles/s  cycle p50= 3181.2us  p99=  3751.8us
  valkey Lock (16c, appendonly=no)                                 11103 cycles/s  cycle p50= 1423.5us  p99=  1675.4us
  valkey Lock (16c, appendfsync=always)                             3146 cycles/s  cycle p50= 4910.0us  p99=  6591.6us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        707022 msgs/s (   43.2 MiB/s)  batch p50=   86.2us  p99=   146.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 480207 msgs/s (   29.3 MiB/s)  batch p50=  132.3us  p99=   252.2us
  nats JS Memory pub  (bounded stream, pipelined)                 298402 msgs/s (   18.2 MiB/s)  batch p50=  186.8us  p99=   705.6us
  rvisor Ring append  (WAL buffered, durable=true)                666640 msgs/s (   40.7 MiB/s)  batch p50=  101.3us  p99=   212.3us
  nats JS File pub    (default sync=2m, buffered)                 204899 msgs/s (   12.5 MiB/s)  batch p50=  289.8us  p99=   884.0us
  rvisor Ring append  (WAL fdatasync, durable=true)                47525 msgs/s (    2.9 MiB/s)  batch p50= 1317.0us  p99=  1833.2us
  nats JS File pub    (sync_interval=always fsync)                   892 msgs/s (    0.1 MiB/s)  batch p50=71233.2us  p99= 72033.3us
  rvisor Ring fetch   (mem, durable=false)                        794624 msgs/s (   48.5 MiB/s)  batch p50=   76.1us  p99=   131.5us
  nats JS Memory pull (ack_policy=none)                           303869 msgs/s (   18.5 MiB/s)  batch p50=  202.9us  p99=   364.3us
  rvisor Ring fetch   (WAL buffered)                              772929 msgs/s (   47.2 MiB/s)  batch p50=   83.1us  p99=   146.2us
  nats JS File pull   (default sync=2m)                           288625 msgs/s (   17.6 MiB/s)  batch p50=  207.9us  p99=   421.3us
  rvisor Ring fetch   (WAL fdatasync)                             782486 msgs/s (   47.8 MiB/s)  batch p50=   75.3us  p99=    97.5us
  nats JS File pull   (sync_interval=always)                      185359 msgs/s (   11.3 MiB/s)  batch p50=  228.8us  p99=   251.9us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2617930 msgs/s (  159.8 MiB/s)  batch p50=   89.6us  p99=   158.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1468421 msgs/s (   89.6 MiB/s)  batch p50=  165.6us  p99=   298.0us
  nats JS Memory pub  (bounded stream, pipelined)                 584166 msgs/s (   35.7 MiB/s)  batch p50=  353.4us  p99=  1282.3us
  rvisor Ring append  (WAL buffered, durable=true)               2015534 msgs/s (  123.0 MiB/s)  batch p50=  115.3us  p99=   210.4us
  nats JS File pub    (default sync=2m, buffered)                 364340 msgs/s (   22.2 MiB/s)  batch p50=  656.1us  p99=  1275.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               170051 msgs/s (   10.4 MiB/s)  batch p50= 1507.9us  p99=  1826.2us
  nats JS File pub    (sync_interval=always fsync)                   948 msgs/s (    0.1 MiB/s)  batch p50=264609.6us  p99=264609.6us
  rvisor Ring fetch   (mem, durable=false)                       2839103 msgs/s (  173.3 MiB/s)  batch p50=   84.2us  p99=   120.5us
  nats JS Memory pull (ack_policy=none)                           737723 msgs/s (   45.0 MiB/s)  batch p50=  316.0us  p99=   559.1us
  rvisor Ring fetch   (WAL buffered)                             2540075 msgs/s (  155.0 MiB/s)  batch p50=   93.3us  p99=   162.6us
  nats JS File pull   (default sync=2m)                           657429 msgs/s (   40.1 MiB/s)  batch p50=  345.4us  p99=   708.2us
  rvisor Ring fetch   (WAL fdatasync)                            2642051 msgs/s (  161.3 MiB/s)  batch p50=   88.4us  p99=   145.6us
  nats JS File pull   (sync_interval=always)                      516143 msgs/s (   31.5 MiB/s)  batch p50=  399.3us  p99=   399.3us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5781407 msgs/s (  352.9 MiB/s)  batch p50=  131.5us  p99=   431.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                2750046 msgs/s (  167.8 MiB/s)  batch p50=  327.2us  p99=   626.4us
  nats JS Memory pub  (bounded stream, pipelined)                 864860 msgs/s (   52.8 MiB/s)  batch p50= 1024.7us  p99=  1795.1us
  rvisor Ring append  (WAL buffered, durable=true)               5567498 msgs/s (  339.8 MiB/s)  batch p50=  166.0us  p99=   245.5us
  nats JS File pub    (default sync=2m, buffered)                 453847 msgs/s (   27.7 MiB/s)  batch p50= 2059.9us  p99=  2707.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               696965 msgs/s (   42.5 MiB/s)  batch p50= 1457.2us  p99=  1684.1us
  nats JS File pub    (sync_interval=always fsync)                   891 msgs/s (    0.1 MiB/s)  batch p50=1149640.7us  p99=1149640.7us
  rvisor Ring fetch   (mem, durable=false)                       7646941 msgs/s (  466.7 MiB/s)  batch p50=  117.5us  p99=   136.4us
  nats JS Memory pull (ack_policy=none)                          1303536 msgs/s (   79.6 MiB/s)  batch p50=  630.2us  p99=  1594.2us
  rvisor Ring fetch   (WAL buffered)                             6756512 msgs/s (  412.4 MiB/s)  batch p50=  120.1us  p99=   209.5us
  nats JS File pull   (default sync=2m)                          1145997 msgs/s (   69.9 MiB/s)  batch p50=  726.2us  p99=  1336.9us
  rvisor Ring fetch   (WAL fdatasync)                            6979859 msgs/s (  426.0 MiB/s)  batch p50=  131.0us  p99=   213.7us
  nats JS File pull   (sync_interval=always)                      639235 msgs/s (   39.0 MiB/s)  batch p50= 1601.6us  p99=  1601.6us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        645065 msgs/s (  157.5 MiB/s)  batch p50=   93.1us  p99=   193.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                 487374 msgs/s (  119.0 MiB/s)  batch p50=  133.9us  p99=   244.9us
  nats JS Memory pub  (bounded stream, pipelined)                 292787 msgs/s (   71.5 MiB/s)  batch p50=  199.5us  p99=   610.2us
  rvisor Ring append  (WAL buffered, durable=true)                525849 msgs/s (  128.4 MiB/s)  batch p50=  115.1us  p99=   201.9us
  nats JS File pub    (default sync=2m, buffered)                 204978 msgs/s (   50.0 MiB/s)  batch p50=  294.7us  p99=   611.6us
  rvisor Ring append  (WAL fdatasync, durable=true)                42810 msgs/s (   10.5 MiB/s)  batch p50= 1396.2us  p99=  1972.8us
  nats JS File pub    (sync_interval=always fsync)                   935 msgs/s (    0.2 MiB/s)  batch p50=65798.7us  p99= 67497.0us
  rvisor Ring fetch   (mem, durable=false)                        730603 msgs/s (  178.4 MiB/s)  batch p50=   84.3us  p99=   113.8us
  nats JS Memory pull (ack_policy=none)                           259209 msgs/s (   63.3 MiB/s)  batch p50=  234.1us  p99=   514.0us
  rvisor Ring fetch   (WAL buffered)                              726492 msgs/s (  177.4 MiB/s)  batch p50=   82.2us  p99=   143.4us
  nats JS File pull   (default sync=2m)                           263764 msgs/s (   64.4 MiB/s)  batch p50=  225.5us  p99=   530.8us
  rvisor Ring fetch   (WAL fdatasync)                             718696 msgs/s (  175.5 MiB/s)  batch p50=   84.6us  p99=   104.9us
  nats JS File pull   (sync_interval=always)                      149219 msgs/s (   36.4 MiB/s)  batch p50=  246.7us  p99=   281.1us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1931543 msgs/s (  471.6 MiB/s)  batch p50=  123.6us  p99=   276.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1260265 msgs/s (  307.7 MiB/s)  batch p50=  188.5us  p99=   337.6us
  nats JS Memory pub  (bounded stream, pipelined)                 544587 msgs/s (  133.0 MiB/s)  batch p50=  401.1us  p99=  1110.8us
  rvisor Ring append  (WAL buffered, durable=true)               1441709 msgs/s (  352.0 MiB/s)  batch p50=  165.3us  p99=   334.8us
  nats JS File pub    (default sync=2m, buffered)                 333376 msgs/s (   81.4 MiB/s)  batch p50=  700.1us  p99=  1183.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               183076 msgs/s (   44.7 MiB/s)  batch p50= 1264.4us  p99=  2631.4us
  nats JS File pub    (sync_interval=always fsync)                   852 msgs/s (    0.2 MiB/s)  batch p50=281473.7us  p99=281473.7us
  rvisor Ring fetch   (mem, durable=false)                       2372243 msgs/s (  579.2 MiB/s)  batch p50=   99.7us  p99=   144.4us
  nats JS Memory pull (ack_policy=none)                           659662 msgs/s (  161.1 MiB/s)  batch p50=  372.0us  p99=   526.2us
  rvisor Ring fetch   (WAL buffered)                             2291101 msgs/s (  559.4 MiB/s)  batch p50=   98.6us  p99=   193.4us
  nats JS File pull   (default sync=2m)                           552144 msgs/s (  134.8 MiB/s)  batch p50=  380.2us  p99=   763.4us
  rvisor Ring fetch   (WAL fdatasync)                            2434690 msgs/s (  594.4 MiB/s)  batch p50=   98.7us  p99=   128.7us
  nats JS File pull   (sync_interval=always)                      536584 msgs/s (  131.0 MiB/s)  batch p50=  404.5us  p99=   404.5us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       3894492 msgs/s (  950.8 MiB/s)  batch p50=  227.7us  p99=   578.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                2233130 msgs/s (  545.2 MiB/s)  batch p50=  422.8us  p99=   777.8us
  nats JS Memory pub  (bounded stream, pipelined)                 835458 msgs/s (  204.0 MiB/s)  batch p50=  962.8us  p99=  1932.1us
  rvisor Ring append  (WAL buffered, durable=true)               2338590 msgs/s (  570.9 MiB/s)  batch p50=  422.2us  p99=   560.6us
  nats JS File pub    (default sync=2m, buffered)                 411058 msgs/s (  100.4 MiB/s)  batch p50= 2337.3us  p99=  3153.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               510706 msgs/s (  124.7 MiB/s)  batch p50= 1782.1us  p99=  2702.8us
  nats JS File pub    (sync_interval=always fsync)                   727 msgs/s (    0.2 MiB/s)  batch p50=1409130.0us  p99=1409130.0us
  rvisor Ring fetch   (mem, durable=false)                       5588946 msgs/s ( 1364.5 MiB/s)  batch p50=  140.5us  p99=   195.0us
  nats JS Memory pull (ack_policy=none)                          1093885 msgs/s (  267.1 MiB/s)  batch p50=  770.6us  p99=  2021.6us
  rvisor Ring fetch   (WAL buffered)                             5489739 msgs/s ( 1340.3 MiB/s)  batch p50=  159.7us  p99=   216.6us
  nats JS File pull   (default sync=2m)                           921302 msgs/s (  224.9 MiB/s)  batch p50=  816.2us  p99=  1484.9us
  rvisor Ring fetch   (WAL fdatasync)                            5534502 msgs/s ( 1351.2 MiB/s)  batch p50=  149.1us  p99=   339.4us
  nats JS File pull   (sync_interval=always)                      471061 msgs/s (  115.0 MiB/s)  batch p50= 2173.5us  p99=  2173.5us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        459189 msgs/s (  448.4 MiB/s)  batch p50=  129.7us  p99=   285.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 401338 msgs/s (  391.9 MiB/s)  batch p50=  156.3us  p99=   267.7us
  nats JS Memory pub  (bounded stream, pipelined)                 209574 msgs/s (  204.7 MiB/s)  batch p50=  279.8us  p99=   848.8us
  rvisor Ring append  (WAL buffered, durable=true)                351685 msgs/s (  343.4 MiB/s)  batch p50=  172.4us  p99=   349.5us
  nats JS File pub    (default sync=2m, buffered)                 159007 msgs/s (  155.3 MiB/s)  batch p50=  370.4us  p99=   821.2us
  rvisor Ring append  (WAL fdatasync, durable=true)                39248 msgs/s (   38.3 MiB/s)  batch p50= 1528.9us  p99=  2356.9us
  nats JS File pub    (sync_interval=always fsync)                   982 msgs/s (    1.0 MiB/s)  batch p50=65239.1us  p99= 65369.5us
  rvisor Ring fetch   (mem, durable=false)                        592174 msgs/s (  578.3 MiB/s)  batch p50=   99.8us  p99=   182.7us
  nats JS Memory pull (ack_policy=none)                           231944 msgs/s (  226.5 MiB/s)  batch p50=  264.1us  p99=   418.6us
  rvisor Ring fetch   (WAL buffered)                              596256 msgs/s (  582.3 MiB/s)  batch p50=   99.1us  p99=   191.5us
  nats JS File pull   (default sync=2m)                           204681 msgs/s (  199.9 MiB/s)  batch p50=  263.0us  p99=   694.2us
  rvisor Ring fetch   (WAL fdatasync)                             612519 msgs/s (  598.2 MiB/s)  batch p50=   97.4us  p99=   140.6us
  nats JS File pull   (sync_interval=always)                      129654 msgs/s (  126.6 MiB/s)  batch p50=  273.2us  p99=   274.2us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1144487 msgs/s ( 1117.7 MiB/s)  batch p50=  206.5us  p99=   369.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 951072 msgs/s (  928.8 MiB/s)  batch p50=  241.4us  p99=   522.8us
  nats JS Memory pub  (bounded stream, pipelined)                 375224 msgs/s (  366.4 MiB/s)  batch p50=  603.7us  p99=  1624.4us
  rvisor Ring append  (WAL buffered, durable=true)                592164 msgs/s (  578.3 MiB/s)  batch p50=  408.2us  p99=   831.9us
  nats JS File pub    (default sync=2m, buffered)                 228134 msgs/s (  222.8 MiB/s)  batch p50=  972.2us  p99=  1791.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               100506 msgs/s (   98.2 MiB/s)  batch p50= 2010.5us  p99=  7444.0us
  nats JS File pub    (sync_interval=always fsync)                   899 msgs/s (    0.9 MiB/s)  batch p50=271385.2us  p99=271385.2us
  rvisor Ring fetch   (mem, durable=false)                       1748093 msgs/s ( 1707.1 MiB/s)  batch p50=  130.4us  p99=   204.5us
  nats JS Memory pull (ack_policy=none)                           479170 msgs/s (  467.9 MiB/s)  batch p50=  475.4us  p99=  1279.2us
  rvisor Ring fetch   (WAL buffered)                             1713744 msgs/s ( 1673.6 MiB/s)  batch p50=  128.7us  p99=   314.0us
  nats JS File pull   (default sync=2m)                           364928 msgs/s (  356.4 MiB/s)  batch p50=  495.9us  p99=  2795.2us
  rvisor Ring fetch   (WAL fdatasync)                            1367317 msgs/s ( 1335.3 MiB/s)  batch p50=  173.6us  p99=   271.2us
  nats JS File pull   (sync_interval=always)                      247868 msgs/s (  242.1 MiB/s)  batch p50=  597.7us  p99=   597.7us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1604934 msgs/s ( 1567.3 MiB/s)  batch p50=  581.1us  p99=   871.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                1618310 msgs/s ( 1580.4 MiB/s)  batch p50=  574.7us  p99=   748.7us
  nats JS Memory pub  (bounded stream, pipelined)                 499442 msgs/s (  487.7 MiB/s)  batch p50= 1843.3us  p99=  3227.4us
  rvisor Ring append  (WAL buffered, durable=true)                800614 msgs/s (  781.8 MiB/s)  batch p50= 1204.7us  p99=  1651.3us
  nats JS File pub    (default sync=2m, buffered)                 321701 msgs/s (  314.2 MiB/s)  batch p50= 2893.5us  p99=  3910.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               221242 msgs/s (  216.1 MiB/s)  batch p50= 4187.8us  p99=  6254.9us
  nats JS File pub    (sync_interval=always fsync)                   852 msgs/s (    0.8 MiB/s)  batch p50=1201677.5us  p99=1201677.5us
  rvisor Ring fetch   (mem, durable=false)                       2318150 msgs/s ( 2263.8 MiB/s)  batch p50=  342.3us  p99=   541.8us
  nats JS Memory pull (ack_policy=none)                           671790 msgs/s (  656.0 MiB/s)  batch p50= 1322.2us  p99=  2783.9us
  rvisor Ring fetch   (WAL buffered)                             1969303 msgs/s ( 1923.1 MiB/s)  batch p50=  385.5us  p99=   853.2us
  nats JS File pull   (default sync=2m)                           596340 msgs/s (  582.4 MiB/s)  batch p50= 1091.3us  p99=  3462.0us
  rvisor Ring fetch   (WAL fdatasync)                            2359690 msgs/s ( 2304.4 MiB/s)  batch p50=  357.3us  p99=   838.7us
  nats JS File pull   (sync_interval=always)                      371069 msgs/s (  362.4 MiB/s)  batch p50= 2759.2us  p99=  2759.2us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        292563 msgs/s ( 1142.8 MiB/s)  batch p50=  200.4us  p99=   402.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 279405 msgs/s ( 1091.4 MiB/s)  batch p50=  218.6us  p99=   327.1us
  nats JS Memory pub  (bounded stream, pipelined)                 125786 msgs/s (  491.4 MiB/s)  batch p50=  406.4us  p99=  1438.9us
  rvisor Ring append  (WAL buffered, durable=true)                169711 msgs/s (  662.9 MiB/s)  batch p50=  349.4us  p99=   656.0us
  nats JS File pub    (default sync=2m, buffered)                 103348 msgs/s (  403.7 MiB/s)  batch p50=  568.4us  p99=  1420.9us
  rvisor Ring append  (WAL fdatasync, durable=true)                24834 msgs/s (   97.0 MiB/s)  batch p50= 2076.6us  p99=  5357.8us
  nats JS File pub    (sync_interval=always fsync)                    52 msgs/s (    0.2 MiB/s)  batch p50=216556.3us  p99=270001.5us
  rvisor Ring fetch   (mem, durable=false)                        457237 msgs/s ( 1786.1 MiB/s)  batch p50=  121.7us  p99=   375.8us
  nats JS Memory pull (ack_policy=none)                           153128 msgs/s (  598.2 MiB/s)  batch p50=  399.9us  p99=   936.6us
  rvisor Ring fetch   (WAL buffered)                              390918 msgs/s ( 1527.0 MiB/s)  batch p50=  129.9us  p99=   548.8us
  nats JS File pull   (default sync=2m)                           144867 msgs/s (  565.9 MiB/s)  batch p50=  316.6us  p99=  1771.3us
  rvisor Ring fetch   (WAL fdatasync)                             432050 msgs/s ( 1687.7 MiB/s)  batch p50=  126.7us  p99=   220.2us
  nats JS File pull   (sync_interval=always)                       82950 msgs/s (  324.0 MiB/s)  batch p50=  537.7us  p99=   561.6us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        368039 msgs/s ( 1437.7 MiB/s)  batch p50=  654.0us  p99=  1112.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 507837 msgs/s ( 1983.7 MiB/s)  batch p50=  488.6us  p99=   654.7us
  nats JS Memory pub  (bounded stream, pipelined)                 167900 msgs/s (  655.9 MiB/s)  batch p50= 1410.3us  p99=  2457.7us
  rvisor Ring append  (WAL buffered, durable=true)                207896 msgs/s (  812.1 MiB/s)  batch p50= 1169.5us  p99=  1424.7us
  nats JS File pub    (default sync=2m, buffered)                 130671 msgs/s (  510.4 MiB/s)  batch p50= 1685.0us  p99=  3050.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                54452 msgs/s (  212.7 MiB/s)  batch p50= 4551.6us  p99=  5495.4us
  nats JS File pub    (sync_interval=always fsync)                   635 msgs/s (    2.5 MiB/s)  batch p50=346382.4us  p99=346382.4us
  rvisor Ring fetch   (mem, durable=false)                        572567 msgs/s ( 2236.6 MiB/s)  batch p50=  327.9us  p99=  1393.0us
  nats JS Memory pull (ack_policy=none)                           237753 msgs/s (  928.7 MiB/s)  batch p50= 1061.4us  p99=  1457.6us
  rvisor Ring fetch   (WAL buffered)                              535002 msgs/s ( 2089.9 MiB/s)  batch p50=  418.5us  p99=   791.6us
  nats JS File pull   (default sync=2m)                           200321 msgs/s (  782.5 MiB/s)  batch p50=  915.5us  p99=  2447.4us
  rvisor Ring fetch   (WAL fdatasync)                             470997 msgs/s ( 1839.8 MiB/s)  batch p50=  483.2us  p99=   951.7us
  nats JS File pull   (sync_interval=always)                      128631 msgs/s (  502.5 MiB/s)  batch p50= 1506.1us  p99=  1506.1us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        466974 msgs/s ( 1824.1 MiB/s)  batch p50= 2163.7us  p99=  2285.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                 693697 msgs/s ( 2709.8 MiB/s)  batch p50= 1237.2us  p99=  1751.3us
  nats JS Memory pub  (bounded stream, pipelined)                 188983 msgs/s (  738.2 MiB/s)  batch p50= 5305.3us  p99=  5801.7us
  rvisor Ring append  (WAL buffered, durable=true)                190447 msgs/s (  743.9 MiB/s)  batch p50= 5310.9us  p99=  6123.8us
  nats JS File pub    (default sync=2m, buffered)                 175589 msgs/s (  685.9 MiB/s)  batch p50= 5522.0us  p99=  6093.3us
  rvisor Ring append  (WAL fdatasync, durable=true)                81372 msgs/s (  317.9 MiB/s)  batch p50=11718.3us  p99= 16451.3us
  nats JS File pub    (sync_interval=always fsync)                   790 msgs/s (    3.1 MiB/s)  batch p50=1296942.2us  p99=1296942.2us
  rvisor Ring fetch   (mem, durable=false)                        545445 msgs/s ( 2130.6 MiB/s)  batch p50= 1402.9us  p99=  1846.4us
  nats JS Memory pull (ack_policy=none)                           345432 msgs/s ( 1349.3 MiB/s)  batch p50= 3082.7us  p99=  3793.7us
  rvisor Ring fetch   (WAL buffered)                              470887 msgs/s ( 1839.4 MiB/s)  batch p50= 1389.6us  p99=  1712.7us
  nats JS File pull   (default sync=2m)                           277438 msgs/s ( 1083.7 MiB/s)  batch p50= 3204.7us  p99=  4488.0us
  rvisor Ring fetch   (WAL fdatasync)                             469050 msgs/s ( 1832.2 MiB/s)  batch p50= 1949.8us  p99=  3363.3us
  nats JS File pull   (sync_interval=always)                      151477 msgs/s (  591.7 MiB/s)  batch p50= 6759.7us  p99=  6759.7us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                16779910 msgs/s ( 1024.2 MiB/s)  wave p50=  410.4us  p99=  1079.8us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2435283 msgs/s ( 2378.2 MiB/s)  wave p50=  489.1us  p99=  1678.2us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   342352 msgs/s | put=   773615 (p50=  78.9us) | consume=   614124 (p50=  84.2us, p99=  146.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   240766 msgs/s | put=   768845 (p50=  79.3us) | consume=   350537 (p50= 160.1us, p99=  287.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   160738 msgs/s | put=   326081 (p50= 189.8us) | consume=   317000 (p50= 196.8us, p99=  316.3us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    98290 msgs/s | put=   288544 (p50= 198.5us) | consume=   149070 (p50= 401.6us, p99= 1037.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   421789 msgs/s | put=   750125 (p50=  80.5us) | consume=   963630 (p50= 202.4us, p99= 3070.6us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   139829 msgs/s | put=   288791 (p50= 195.5us) | consume=   271083 (p50= 864.8us, p99= 2211.0us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  1024599 msgs/s | put=  2847707 (p50=  85.8us) | consume=  1600430 (p50=  91.3us, p99=  142.8us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   727525 msgs/s | put=  2728842 (p50=  88.9us) | consume=   991998 (p50= 193.7us, p99=  309.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   286777 msgs/s | put=   499122 (p50= 420.4us) | consume=   674078 (p50= 361.3us, p99=  709.8us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   179330 msgs/s | put=   451519 (p50= 425.6us) | consume=   297480 (p50= 779.6us, p99= 1622.3us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1049287 msgs/s | put=  2638756 (p50=  91.3us) | consume=  1741974 (p50= 341.8us, p99= 4000.9us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   180240 msgs/s | put=   446195 (p50= 465.7us) | consume=   302389 (p50=3276.1us, p99= 5641.7us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   276078 msgs/s | put=   582367 (p50= 102.6us) | consume=   524927 (p50= 109.5us, p99=  189.8us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   194611 msgs/s | put=   611291 (p50= 100.7us) | consume=   285505 (p50= 201.0us, p99=  345.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   101708 msgs/s | put=   191917 (p50= 295.2us) | consume=   216383 (p50= 280.8us, p99=  563.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    77166 msgs/s | put=   208689 (p50= 280.3us) | consume=   122441 (p50= 490.1us, p99=  975.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   336677 msgs/s | put=   585038 (p50= 102.3us) | consume=   793075 (p50= 277.4us, p99=  812.7us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   101563 msgs/s | put=   185251 (p50= 303.5us) | consume=   224820 (p50=1057.7us, p99= 2181.9us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   524881 msgs/s | put=  1218023 (p50= 149.3us) | consume=   922346 (p50= 173.0us, p99=  309.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   446105 msgs/s | put=  1964963 (p50= 125.3us) | consume=   577131 (p50= 256.2us, p99=  338.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   190824 msgs/s | put=   317327 (p50= 658.5us) | consume=   478670 (p50= 509.9us, p99=  623.4us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   139973 msgs/s | put=   324798 (p50= 580.8us) | consume=   245978 (p50= 973.6us, p99= 1851.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   605457 msgs/s | put=  1896846 (p50= 119.6us) | consume=   889319 (p50= 464.1us, p99= 5765.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   150348 msgs/s | put=   332397 (p50= 637.2us) | consume=   274514 (p50=3529.4us, p99= 5155.7us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 55.51s
```

### Run 3

```text
running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              12598 ops/s     op p50=   75.9us  p99=   126.1us
  valkey SET      (64B, 1c, P=1, mem)                              11652 ops/s     op p50=   81.7us  p99=   139.5us
  rvisor DictGet  (64B, 1c, P=1, mem)                              12669 ops/s     op p50=   76.0us  p99=   121.7us
  valkey GET      (64B, 1c, P=1, mem)                              11541 ops/s     op p50=   83.2us  p99=   141.5us
  rvisor DictPut  (64B, 1c, P=64, mem)                            655853 ops/s     wave p50=   93.1us  p99=   156.9us
  valkey SET      (64B, 1c, P=64, mem)                            609357 ops/s     wave p50=  100.5us  p99=   181.9us
  rvisor DictGet  (64B, 1c, P=64, mem)                            707247 ops/s     wave p50=   86.6us  p99=   142.4us
  valkey GET      (64B, 1c, P=64, mem)                            638534 ops/s     wave p50=   96.4us  p99=   147.6us
  rvisor DictPut  (64B, 16c, P=1, mem)                            141052 ops/s     op p50=  111.0us  p99=   167.8us
  valkey SET      (64B, 16c, P=1, mem)                             33599 ops/s     op p50=  473.5us  p99=   533.8us
  rvisor DictGet  (64B, 16c, P=1, mem)                            142697 ops/s     op p50=  110.5us  p99=   165.9us
  valkey GET      (64B, 16c, P=1, mem)                             33461 ops/s     op p50=  472.2us  p99=   556.5us
  rvisor DictPut  (64B, 16c, P=16, mem)                           851764 ops/s     wave p50=  282.9us  p99=   614.2us
  valkey SET      (64B, 16c, P=16, mem)                           479843 ops/s     wave p50=  524.6us  p99=   630.9us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2131903 ops/s     wave p50=  115.4us  p99=   171.1us
  valkey GET      (64B, 16c, P=16, mem)                           488058 ops/s     wave p50=  513.1us  p99=   618.2us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12588 ops/s     op p50=   74.9us  p99=   140.2us
  valkey SET      (1024B, 1c, P=1, mem)                            11997 ops/s     op p50=   79.4us  p99=   135.4us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            12794 ops/s     op p50=   74.7us  p99=   127.3us
  valkey GET      (1024B, 1c, P=1, mem)                            11862 ops/s     op p50=   81.0us  p99=   137.8us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          579770 ops/s     wave p50=  105.8us  p99=   182.2us
  valkey SET      (1024B, 1c, P=64, mem)                          291234 ops/s     wave p50=  217.6us  p99=   372.3us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          599455 ops/s     wave p50=  100.1us  p99=   196.2us
  valkey GET      (1024B, 1c, P=64, mem)                          534142 ops/s     wave p50=  112.7us  p99=   204.1us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          183357 ops/s     op p50=  103.5us  p99=   183.3us
  valkey SET      (1024B, 16c, P=1, mem)                           32005 ops/s     op p50=  481.9us  p99=   704.0us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          357407 ops/s     op p50=   22.6us  p99=   163.0us
  valkey GET      (1024B, 16c, P=1, mem)                           32215 ops/s     op p50=  477.9us  p99=  1093.1us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         826639 ops/s     wave p50=  231.8us  p99=  1390.7us
  valkey SET      (1024B, 16c, P=16, mem)                         334374 ops/s     wave p50=  751.7us  p99=  1806.9us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2835037 ops/s     wave p50=   56.1us  p99=   184.3us
  valkey GET      (1024B, 16c, P=16, mem)                         372151 ops/s     wave p50=  640.4us  p99=  2680.4us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1638897 keys/s    batch p50=   33.4us  p99=   104.3us
  valkey MSET     (64B, 1c, B=64, mem)                            667571 keys/s    batch p50=  110.5us  p99=   246.3us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2072163 keys/s    batch p50=   25.9us  p99=    84.6us
  valkey MGET     (64B, 1c, B=64, mem)                           1712736 keys/s    batch p50=   32.0us  p99=    96.7us
  rvisor DictPut  (64B, 16c, B=64, mem)                          1941838 keys/s    batch p50=  218.7us  p99=  2492.5us
  valkey MSET     (64B, 16c, B=64, mem)                          1435940 keys/s    batch p50=  653.6us  p99=  1054.4us
  rvisor DictGet  (64B, 16c, B=64, mem)                         10264323 keys/s    batch p50=   54.4us  p99=   211.8us
  valkey MGET     (64B, 16c, B=64, mem)                          1527942 keys/s    batch p50=  631.6us  p99=  1613.4us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          488616 keys/s    batch p50=  119.6us  p99=   257.0us
  valkey MSET     (1024B, 1c, B=64, mem)                          424185 keys/s    batch p50=  138.5us  p99=   276.7us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          473682 keys/s    batch p50=  134.7us  p99=   250.5us
  valkey MGET     (1024B, 1c, B=64, mem)                          498234 keys/s    batch p50=  130.8us  p99=   256.4us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        1344349 keys/s    batch p50=  406.8us  p99=  3346.7us
  valkey MSET     (1024B, 16c, B=64, mem)                         971727 keys/s    batch p50= 1019.2us  p99=  1586.6us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        6622343 keys/s    batch p50=   84.9us  p99=   323.1us
  valkey MGET     (1024B, 16c, B=64, mem)                         954061 keys/s    batch p50= 1047.2us  p99=  1901.6us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    12612 ops/s     op p50=   77.3us  p99=   140.3us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     12277 ops/s     op p50=   77.3us  p99=   135.7us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      806 ops/s     op p50= 1223.1us  p99=  1514.1us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    12235 ops/s     op p50=   78.2us  p99=   132.6us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 819 ops/s     op p50= 1207.2us  p99=  1679.7us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  144554 ops/s     op p50=  108.7us  p99=   154.0us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    80384 ops/s     op p50=  138.7us  p99=   638.3us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    9115 ops/s     op p50= 1660.8us  p99=  2417.3us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   35056 ops/s     op p50=  453.6us  p99=   514.4us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               9011 ops/s     op p50= 1633.7us  p99=  2978.8us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 476872 keys/s    batch p50= 1928.1us  p99=  4090.2us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            477477 keys/s    batch p50= 1934.9us  p99=  3719.1us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 13195 ops/s     op p50=   72.9us  p99=   124.0us
  valkey INCRBY     (1c, P=1, mem)                                 11930 ops/s     op p50=   79.3us  p99=   138.8us
  rvisor CounterAdd (1c, P=64, mem)                               771106 ops/s     wave p50=   78.9us  p99=   134.9us
  valkey INCRBY     (1c, P=64, mem)                               641880 ops/s     wave p50=   94.8us  p99=   157.5us
  rvisor CounterAdd (16c, P=1, mem)                               144554 ops/s     op p50=  109.2us  p99=   164.4us
  valkey INCRBY     (16c, P=1, mem)                                32871 ops/s     op p50=  492.9us  p99=   605.2us
  rvisor CounterAdd (16c, P=16, mem)                             2107521 ops/s     wave p50=  114.0us  p99=   185.5us
  valkey INCRBY     (16c, P=16, mem)                              506047 ops/s     wave p50=  492.8us  p99=   698.2us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         788 ops/s     op p50= 1252.4us  p99=  1507.7us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    767 ops/s     op p50= 1192.4us  p99=  2263.8us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                       9575 ops/s     op p50= 1608.9us  p99=  1871.8us
  valkey INCRBY     (16c, P=1, appendfsync=always)                  3688 ops/s     op p50= 1613.6us  p99= 34116.8us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    127045 ops/s     wave p50= 1778.4us  p99=  2032.7us
  valkey INCRBY     (16c, P=16, appendfsync=always)               106925 ops/s     wave p50= 2099.4us  p99=  3661.7us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             13547 ops/s     op p50=   70.6us  p99=   123.0us
  valkey Lua EVAL bound (1c, P=1, mem)                             10831 ops/s     op p50=   87.7us  p99=   156.8us
  rvisor BoundedCounter (16c, P=1, mem)                           168745 ops/s     op p50=  104.5us  p99=   170.0us
  valkey Lua EVAL bound (16c, P=1, mem)                            31263 ops/s     op p50=  499.1us  p99=   630.3us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4415 cycles/s  cycle p50=  219.1us  p99=   316.3us
  rvisor Lock (1c, WAL buffered)                                    4280 cycles/s  cycle p50=  226.4us  p99=   321.1us
  rvisor Lock (1c, WAL fdatasync)                                    379 cycles/s  cycle p50= 2560.4us  p99=  3732.0us
  valkey Lock (1c, appendonly=no)                                   3762 cycles/s  cycle p50=  257.1us  p99=   374.0us
  valkey Lock (1c, appendfsync=always)                               393 cycles/s  cycle p50= 2503.6us  p99=  2879.4us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  47655 cycles/s  cycle p50=  329.8us  p99=   433.3us
  rvisor Lock (16c, WAL buffered)                                  39874 cycles/s  cycle p50=  375.0us  p99=   669.1us
  rvisor Lock (16c, WAL fdatasync)                                  3453 cycles/s  cycle p50= 3697.0us  p99=  9696.0us
  valkey Lock (16c, appendonly=no)                                 10935 cycles/s  cycle p50= 1443.6us  p99=  1664.2us
  valkey Lock (16c, appendfsync=always)                             2305 cycles/s  cycle p50= 7292.5us  p99= 11711.3us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        706256 msgs/s (   43.1 MiB/s)  batch p50=   87.8us  p99=   152.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 445912 msgs/s (   27.2 MiB/s)  batch p50=  139.3us  p99=   248.4us
  nats JS Memory pub  (bounded stream, pipelined)                 318192 msgs/s (   19.4 MiB/s)  batch p50=  186.0us  p99=   515.4us
  rvisor Ring append  (WAL buffered, durable=true)                613583 msgs/s (   37.5 MiB/s)  batch p50=   99.4us  p99=   157.0us
  nats JS File pub    (default sync=2m, buffered)                 216531 msgs/s (   13.2 MiB/s)  batch p50=  280.0us  p99=   557.3us
  rvisor Ring append  (WAL fdatasync, durable=true)                35738 msgs/s (    2.2 MiB/s)  batch p50= 1691.9us  p99=  3181.8us
  nats JS File pub    (sync_interval=always fsync)                   867 msgs/s (    0.1 MiB/s)  batch p50=72307.1us  p99= 72721.5us
  rvisor Ring fetch   (mem, durable=false)                        765967 msgs/s (   46.8 MiB/s)  batch p50=   80.6us  p99=   126.6us
  nats JS Memory pull (ack_policy=none)                           337662 msgs/s (   20.6 MiB/s)  batch p50=  186.6us  p99=   290.0us
  rvisor Ring fetch   (WAL buffered)                              763518 msgs/s (   46.6 MiB/s)  batch p50=   80.5us  p99=   150.9us
  nats JS File pull   (default sync=2m)                           298013 msgs/s (   18.2 MiB/s)  batch p50=  203.4us  p99=   382.5us
  rvisor Ring fetch   (WAL fdatasync)                             735453 msgs/s (   44.9 MiB/s)  batch p50=   81.9us  p99=   118.8us
  nats JS File pull   (sync_interval=always)                      251564 msgs/s (   15.4 MiB/s)  batch p50=  219.3us  p99=   241.2us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2316836 msgs/s (  141.4 MiB/s)  batch p50=   99.9us  p99=   208.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1403861 msgs/s (   85.7 MiB/s)  batch p50=  174.9us  p99=   263.7us
  nats JS Memory pub  (bounded stream, pipelined)                 537212 msgs/s (   32.8 MiB/s)  batch p50=  398.8us  p99=  1333.1us
  rvisor Ring append  (WAL buffered, durable=true)               1900993 msgs/s (  116.0 MiB/s)  batch p50=  120.8us  p99=   254.8us
  nats JS File pub    (default sync=2m, buffered)                 339497 msgs/s (   20.7 MiB/s)  batch p50=  683.7us  p99=  1443.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               129074 msgs/s (    7.9 MiB/s)  batch p50= 1737.1us  p99=  2647.9us
  nats JS File pub    (sync_interval=always fsync)                   557 msgs/s (    0.0 MiB/s)  batch p50=370717.6us  p99=370717.6us
  rvisor Ring fetch   (mem, durable=false)                       2493915 msgs/s (  152.2 MiB/s)  batch p50=   97.6us  p99=   142.8us
  nats JS Memory pull (ack_policy=none)                           703563 msgs/s (   42.9 MiB/s)  batch p50=  336.5us  p99=   785.4us
  rvisor Ring fetch   (WAL buffered)                             2524938 msgs/s (  154.1 MiB/s)  batch p50=   94.9us  p99=   144.9us
  nats JS File pull   (default sync=2m)                           615996 msgs/s (   37.6 MiB/s)  batch p50=  373.0us  p99=  1116.0us
  rvisor Ring fetch   (WAL fdatasync)                            2568674 msgs/s (  156.8 MiB/s)  batch p50=   95.6us  p99=   120.9us
  nats JS File pull   (sync_interval=always)                      479645 msgs/s (   29.3 MiB/s)  batch p50=  464.2us  p99=   464.2us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5518864 msgs/s (  336.8 MiB/s)  batch p50=  142.4us  p99=   508.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                2935710 msgs/s (  179.2 MiB/s)  batch p50=  321.0us  p99=   427.1us
  nats JS Memory pub  (bounded stream, pipelined)                 946577 msgs/s (   57.8 MiB/s)  batch p50=  855.2us  p99=  1649.6us
  rvisor Ring append  (WAL buffered, durable=true)               5898936 msgs/s (  360.0 MiB/s)  batch p50=  165.0us  p99=   206.9us
  nats JS File pub    (default sync=2m, buffered)                 486867 msgs/s (   29.7 MiB/s)  batch p50= 1998.1us  p99=  2554.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               482429 msgs/s (   29.4 MiB/s)  batch p50= 1845.9us  p99=  4628.4us
  nats JS File pub    (sync_interval=always fsync)                   825 msgs/s (    0.1 MiB/s)  batch p50=1240698.9us  p99=1240698.9us
  rvisor Ring fetch   (mem, durable=false)                       7357495 msgs/s (  449.1 MiB/s)  batch p50=  123.7us  p99=   158.4us
  nats JS Memory pull (ack_policy=none)                          1590381 msgs/s (   97.1 MiB/s)  batch p50=  599.2us  p99=   766.5us
  rvisor Ring fetch   (WAL buffered)                             7173358 msgs/s (  437.8 MiB/s)  batch p50=  125.3us  p99=   166.0us
  nats JS File pull   (default sync=2m)                          1165599 msgs/s (   71.1 MiB/s)  batch p50=  705.6us  p99=  1282.2us
  rvisor Ring fetch   (WAL fdatasync)                            7752345 msgs/s (  473.2 MiB/s)  batch p50=  119.5us  p99=   171.7us
  nats JS File pull   (sync_interval=always)                      645809 msgs/s (   39.4 MiB/s)  batch p50= 1585.2us  p99=  1585.2us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        644085 msgs/s (  157.2 MiB/s)  batch p50=   93.7us  p99=   201.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 441382 msgs/s (  107.8 MiB/s)  batch p50=  146.5us  p99=   249.5us
  nats JS Memory pub  (bounded stream, pipelined)                 269055 msgs/s (   65.7 MiB/s)  batch p50=  209.3us  p99=   735.6us
  rvisor Ring append  (WAL buffered, durable=true)                514521 msgs/s (  125.6 MiB/s)  batch p50=  119.9us  p99=   179.0us
  nats JS File pub    (default sync=2m, buffered)                 201187 msgs/s (   49.1 MiB/s)  batch p50=  302.5us  p99=   619.6us
  rvisor Ring append  (WAL fdatasync, durable=true)                42658 msgs/s (   10.4 MiB/s)  batch p50= 1344.2us  p99=  2717.5us
  nats JS File pub    (sync_interval=always fsync)                   282 msgs/s (    0.1 MiB/s)  batch p50=82271.3us  p99=327100.6us
  rvisor Ring fetch   (mem, durable=false)                        667780 msgs/s (  163.0 MiB/s)  batch p50=   91.8us  p99=   144.6us
  nats JS Memory pull (ack_policy=none)                           256798 msgs/s (   62.7 MiB/s)  batch p50=  232.3us  p99=   580.4us
  rvisor Ring fetch   (WAL buffered)                              678724 msgs/s (  165.7 MiB/s)  batch p50=   91.0us  p99=   135.0us
  nats JS File pull   (default sync=2m)                           244970 msgs/s (   59.8 MiB/s)  batch p50=  240.5us  p99=   459.8us
  rvisor Ring fetch   (WAL fdatasync)                             678664 msgs/s (  165.7 MiB/s)  batch p50=   91.7us  p99=   112.3us
  nats JS File pull   (sync_interval=always)                      145149 msgs/s (   35.4 MiB/s)  batch p50=  391.1us  p99=   408.9us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1768323 msgs/s (  431.7 MiB/s)  batch p50=  128.7us  p99=   345.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1207496 msgs/s (  294.8 MiB/s)  batch p50=  195.0us  p99=   341.8us
  nats JS Memory pub  (bounded stream, pipelined)                 520452 msgs/s (  127.1 MiB/s)  batch p50=  404.9us  p99=  1351.1us
  rvisor Ring append  (WAL buffered, durable=true)               1297084 msgs/s (  316.7 MiB/s)  batch p50=  177.1us  p99=   386.1us
  nats JS File pub    (default sync=2m, buffered)                 325012 msgs/s (   79.3 MiB/s)  batch p50=  707.3us  p99=  1434.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               173596 msgs/s (   42.4 MiB/s)  batch p50= 1313.4us  p99=  2157.4us
  nats JS File pub    (sync_interval=always fsync)                   808 msgs/s (    0.2 MiB/s)  batch p50=316078.3us  p99=316078.3us
  rvisor Ring fetch   (mem, durable=false)                       2217925 msgs/s (  541.5 MiB/s)  batch p50=  103.1us  p99=   198.5us
  nats JS Memory pull (ack_policy=none)                           601076 msgs/s (  146.7 MiB/s)  batch p50=  406.7us  p99=   908.9us
  rvisor Ring fetch   (WAL buffered)                             2218291 msgs/s (  541.6 MiB/s)  batch p50=  103.3us  p99=   170.2us
  nats JS File pull   (default sync=2m)                           546488 msgs/s (  133.4 MiB/s)  batch p50=  376.9us  p99=   920.7us
  rvisor Ring fetch   (WAL fdatasync)                            1965260 msgs/s (  479.8 MiB/s)  batch p50=  107.4us  p99=   217.8us
  nats JS File pull   (sync_interval=always)                      133450 msgs/s (   32.6 MiB/s)  batch p50= 1196.9us  p99=  1196.9us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       3944771 msgs/s (  963.1 MiB/s)  batch p50=  226.3us  p99=   484.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                2384383 msgs/s (  582.1 MiB/s)  batch p50=  390.3us  p99=   775.3us
  nats JS Memory pub  (bounded stream, pipelined)                 914441 msgs/s (  223.3 MiB/s)  batch p50=  891.6us  p99=  1671.2us
  rvisor Ring append  (WAL buffered, durable=true)               2510929 msgs/s (  613.0 MiB/s)  batch p50=  348.0us  p99=   558.9us
  nats JS File pub    (default sync=2m, buffered)                 428789 msgs/s (  104.7 MiB/s)  batch p50= 2218.9us  p99=  2889.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               397260 msgs/s (   97.0 MiB/s)  batch p50= 2146.1us  p99=  5031.2us
  nats JS File pub    (sync_interval=always fsync)                   856 msgs/s (    0.2 MiB/s)  batch p50=1195805.8us  p99=1195805.8us
  rvisor Ring fetch   (mem, durable=false)                       5117230 msgs/s ( 1249.3 MiB/s)  batch p50=  135.4us  p99=   401.7us
  nats JS Memory pull (ack_policy=none)                          1196308 msgs/s (  292.1 MiB/s)  batch p50=  752.8us  p99=  1431.3us
  rvisor Ring fetch   (WAL buffered)                             5475815 msgs/s ( 1336.9 MiB/s)  batch p50=  156.1us  p99=   299.1us
  nats JS File pull   (default sync=2m)                          1004852 msgs/s (  245.3 MiB/s)  batch p50=  811.8us  p99=  1320.6us
  rvisor Ring fetch   (WAL fdatasync)                            5746988 msgs/s ( 1403.1 MiB/s)  batch p50=  138.2us  p99=   332.6us
  nats JS File pull   (sync_interval=always)                      678569 msgs/s (  165.7 MiB/s)  batch p50= 1508.7us  p99=  1508.7us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        471533 msgs/s (  460.5 MiB/s)  batch p50=  121.8us  p99=   320.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 429352 msgs/s (  419.3 MiB/s)  batch p50=  147.0us  p99=   230.7us
  nats JS Memory pub  (bounded stream, pipelined)                 242252 msgs/s (  236.6 MiB/s)  batch p50=  226.0us  p99=   848.1us
  rvisor Ring append  (WAL buffered, durable=true)                383174 msgs/s (  374.2 MiB/s)  batch p50=  159.1us  p99=   292.8us
  nats JS File pub    (default sync=2m, buffered)                 169193 msgs/s (  165.2 MiB/s)  batch p50=  340.8us  p99=   900.5us
  rvisor Ring append  (WAL fdatasync, durable=true)                43724 msgs/s (   42.7 MiB/s)  batch p50= 1340.8us  p99=  2111.4us
  nats JS File pub    (sync_interval=always fsync)                   875 msgs/s (    0.9 MiB/s)  batch p50=71572.6us  p99= 73057.1us
  rvisor Ring fetch   (mem, durable=false)                        638997 msgs/s (  624.0 MiB/s)  batch p50=   93.7us  p99=   173.9us
  nats JS Memory pull (ack_policy=none)                           252287 msgs/s (  246.4 MiB/s)  batch p50=  241.2us  p99=   378.5us
  rvisor Ring fetch   (WAL buffered)                              650273 msgs/s (  635.0 MiB/s)  batch p50=   91.6us  p99=   177.8us
  nats JS File pull   (default sync=2m)                           223835 msgs/s (  218.6 MiB/s)  batch p50=  242.0us  p99=   804.1us
  rvisor Ring fetch   (WAL fdatasync)                             614020 msgs/s (  599.6 MiB/s)  batch p50=   91.5us  p99=   183.3us
  nats JS File pull   (sync_interval=always)                      146144 msgs/s (  142.7 MiB/s)  batch p50=  420.4us  p99=   553.9us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1111332 msgs/s ( 1085.3 MiB/s)  batch p50=  202.1us  p99=   446.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1129903 msgs/s ( 1103.4 MiB/s)  batch p50=  220.2us  p99=   269.0us
  nats JS Memory pub  (bounded stream, pipelined)                 408862 msgs/s (  399.3 MiB/s)  batch p50=  536.7us  p99=  1510.1us
  rvisor Ring append  (WAL buffered, durable=true)                626111 msgs/s (  611.4 MiB/s)  batch p50=  389.7us  p99=   723.0us
  nats JS File pub    (default sync=2m, buffered)                 261543 msgs/s (  255.4 MiB/s)  batch p50=  888.1us  p99=  1557.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               128535 msgs/s (  125.5 MiB/s)  batch p50= 1868.4us  p99=  2843.3us
  nats JS File pub    (sync_interval=always fsync)                   788 msgs/s (    0.8 MiB/s)  batch p50=320879.7us  p99=320879.7us
  rvisor Ring fetch   (mem, durable=false)                       1816920 msgs/s ( 1774.3 MiB/s)  batch p50=  121.7us  p99=   389.9us
  nats JS Memory pull (ack_policy=none)                           537357 msgs/s (  524.8 MiB/s)  batch p50=  425.0us  p99=   891.3us
  rvisor Ring fetch   (WAL buffered)                             1513970 msgs/s ( 1478.5 MiB/s)  batch p50=  130.4us  p99=   473.2us
  nats JS File pull   (default sync=2m)                           419682 msgs/s (  409.8 MiB/s)  batch p50=  444.9us  p99=  2393.5us
  rvisor Ring fetch   (WAL fdatasync)                            1704236 msgs/s ( 1664.3 MiB/s)  batch p50=  126.6us  p99=   237.2us
  nats JS File pull   (sync_interval=always)                      216960 msgs/s (  211.9 MiB/s)  batch p50=  524.7us  p99=   524.7us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1509287 msgs/s ( 1473.9 MiB/s)  batch p50=  577.9us  p99=  1155.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                2027015 msgs/s ( 1979.5 MiB/s)  batch p50=  430.8us  p99=   729.3us
  nats JS Memory pub  (bounded stream, pipelined)                 577655 msgs/s (  564.1 MiB/s)  batch p50= 1755.8us  p99=  2478.6us
  rvisor Ring append  (WAL buffered, durable=true)                675964 msgs/s (  660.1 MiB/s)  batch p50= 1426.8us  p99=  1971.1us
  nats JS File pub    (default sync=2m, buffered)                 341093 msgs/s (  333.1 MiB/s)  batch p50= 2802.5us  p99=  3565.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               277548 msgs/s (  271.0 MiB/s)  batch p50= 3491.5us  p99=  4621.8us
  nats JS File pub    (sync_interval=always fsync)                   876 msgs/s (    0.9 MiB/s)  batch p50=1168973.1us  p99=1168973.1us
  rvisor Ring fetch   (mem, durable=false)                       2410497 msgs/s ( 2354.0 MiB/s)  batch p50=  332.9us  p99=   485.2us
  nats JS Memory pull (ack_policy=none)                           724889 msgs/s (  707.9 MiB/s)  batch p50= 1177.3us  p99=  2373.6us
  rvisor Ring fetch   (WAL buffered)                             2209444 msgs/s ( 2157.7 MiB/s)  batch p50=  360.0us  p99=   477.7us
  nats JS File pull   (default sync=2m)                           670296 msgs/s (  654.6 MiB/s)  batch p50= 1120.8us  p99=  2930.4us
  rvisor Ring fetch   (WAL fdatasync)                            2749225 msgs/s ( 2684.8 MiB/s)  batch p50=  319.8us  p99=   432.2us
  nats JS File pull   (sync_interval=always)                      476671 msgs/s (  465.5 MiB/s)  batch p50= 2147.9us  p99=  2147.9us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        310798 msgs/s ( 1214.1 MiB/s)  batch p50=  187.7us  p99=   385.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 338006 msgs/s ( 1320.3 MiB/s)  batch p50=  184.7us  p99=   268.5us
  nats JS Memory pub  (bounded stream, pipelined)                 148894 msgs/s (  581.6 MiB/s)  batch p50=  353.6us  p99=   962.6us
  rvisor Ring append  (WAL buffered, durable=true)                143119 msgs/s (  559.1 MiB/s)  batch p50=  416.1us  p99=   744.2us
  nats JS File pub    (default sync=2m, buffered)                 105917 msgs/s (  413.7 MiB/s)  batch p50=  541.6us  p99=  1204.7us
  rvisor Ring append  (WAL fdatasync, durable=true)                35560 msgs/s (  138.9 MiB/s)  batch p50= 1694.3us  p99=  2548.9us
  nats JS File pub    (sync_interval=always fsync)                   629 msgs/s (    2.5 MiB/s)  batch p50=100241.1us  p99=103266.7us
  rvisor Ring fetch   (mem, durable=false)                        457492 msgs/s ( 1787.1 MiB/s)  batch p50=  117.4us  p99=   370.1us
  nats JS Memory pull (ack_policy=none)                           166616 msgs/s (  650.8 MiB/s)  batch p50=  373.8us  p99=   706.4us
  rvisor Ring fetch   (WAL buffered)                              513273 msgs/s ( 2005.0 MiB/s)  batch p50=  117.0us  p99=   171.7us
  nats JS File pull   (default sync=2m)                           152171 msgs/s (  594.4 MiB/s)  batch p50=  304.2us  p99=  1673.4us
  rvisor Ring fetch   (WAL fdatasync)                             382967 msgs/s ( 1496.0 MiB/s)  batch p50=  143.4us  p99=   348.8us
  nats JS File pull   (sync_interval=always)                      106052 msgs/s (  414.3 MiB/s)  batch p50=  311.6us  p99=   328.4us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        421195 msgs/s ( 1645.3 MiB/s)  batch p50=  538.6us  p99=   922.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 540853 msgs/s ( 2112.7 MiB/s)  batch p50=  452.1us  p99=   634.1us
  nats JS Memory pub  (bounded stream, pipelined)                 218186 msgs/s (  852.3 MiB/s)  batch p50= 1100.9us  p99=  2169.7us
  rvisor Ring append  (WAL buffered, durable=true)                163736 msgs/s (  639.6 MiB/s)  batch p50= 1493.8us  p99=  1758.2us
  nats JS File pub    (default sync=2m, buffered)                 152556 msgs/s (  595.9 MiB/s)  batch p50= 1525.3us  p99=  2427.5us
  rvisor Ring append  (WAL fdatasync, durable=true)                65085 msgs/s (  254.2 MiB/s)  batch p50= 3654.9us  p99=  5461.4us
  nats JS File pub    (sync_interval=always fsync)                   721 msgs/s (    2.8 MiB/s)  batch p50=318681.3us  p99=318681.3us
  rvisor Ring fetch   (mem, durable=false)                        693423 msgs/s ( 2708.7 MiB/s)  batch p50=  317.5us  p99=   589.2us
  nats JS Memory pull (ack_policy=none)                           271417 msgs/s ( 1060.2 MiB/s)  batch p50=  959.2us  p99=  1398.4us
  rvisor Ring fetch   (WAL buffered)                              709744 msgs/s ( 2772.4 MiB/s)  batch p50=  305.4us  p99=   432.5us
  nats JS File pull   (default sync=2m)                           229393 msgs/s (  896.1 MiB/s)  batch p50=  703.2us  p99=  2355.4us
  rvisor Ring fetch   (WAL fdatasync)                             701486 msgs/s ( 2740.2 MiB/s)  batch p50=  307.9us  p99=   804.2us
  nats JS File pull   (sync_interval=always)                      134432 msgs/s (  525.1 MiB/s)  batch p50=  998.1us  p99=   998.1us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        450840 msgs/s ( 1761.1 MiB/s)  batch p50= 2082.3us  p99=  2504.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1102337 msgs/s ( 4306.0 MiB/s)  batch p50=  925.2us  p99=  1012.5us
  nats JS Memory pub  (bounded stream, pipelined)                 212701 msgs/s (  830.9 MiB/s)  batch p50= 4720.5us  p99=  5476.9us
  rvisor Ring append  (WAL buffered, durable=true)                165172 msgs/s (  645.2 MiB/s)  batch p50= 6075.6us  p99=  6512.8us
  nats JS File pub    (default sync=2m, buffered)                 184901 msgs/s (  722.3 MiB/s)  batch p50= 5464.5us  p99=  6009.0us
  rvisor Ring append  (WAL fdatasync, durable=true)                91028 msgs/s (  355.6 MiB/s)  batch p50=11098.4us  p99= 13241.4us
  nats JS File pub    (sync_interval=always fsync)                   799 msgs/s (    3.1 MiB/s)  batch p50=1281711.6us  p99=1281711.6us
  rvisor Ring fetch   (mem, durable=false)                        662549 msgs/s ( 2588.1 MiB/s)  batch p50=  934.5us  p99=  1101.2us
  nats JS Memory pull (ack_policy=none)                           368086 msgs/s ( 1437.8 MiB/s)  batch p50= 2988.1us  p99=  3569.9us
  rvisor Ring fetch   (WAL buffered)                              575550 msgs/s ( 2248.2 MiB/s)  batch p50=  918.6us  p99=  1303.0us
  nats JS File pull   (default sync=2m)                           274923 msgs/s ( 1073.9 MiB/s)  batch p50= 2642.6us  p99=  7723.1us
  rvisor Ring fetch   (WAL fdatasync)                             828729 msgs/s ( 3237.2 MiB/s)  batch p50=  953.5us  p99=  1662.3us
  nats JS File pull   (sync_interval=always)                      161882 msgs/s (  632.4 MiB/s)  batch p50= 6325.3us  p99=  6325.3us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                17668237 msgs/s ( 1078.4 MiB/s)  wave p50=  398.8us  p99=   986.5us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2408429 msgs/s ( 2352.0 MiB/s)  wave p50=  463.9us  p99=  1674.5us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   337630 msgs/s | put=   774203 (p50=  78.2us) | consume=   598742 (p50=  83.1us, p99=  191.1us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   236479 msgs/s | put=   785543 (p50=  78.2us) | consume=   338330 (p50= 164.0us, p99=  268.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   161779 msgs/s | put=   326687 (p50= 190.9us) | consume=   320489 (p50= 191.2us, p99=  383.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   103109 msgs/s | put=   292558 (p50= 194.2us) | consume=   159228 (p50= 385.2us, p99=  828.6us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   429443 msgs/s | put=   750440 (p50=  79.4us) | consume=  1003972 (p50= 190.0us, p99= 3039.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   145998 msgs/s | put=   299054 (p50= 192.7us) | consume=   285263 (p50= 840.3us, p99= 2139.9us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  1023929 msgs/s | put=  2907883 (p50=  82.6us) | consume=  1580433 (p50=  91.0us, p99=  158.8us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   739541 msgs/s | put=  2843956 (p50=  83.0us) | consume=   999433 (p50= 182.5us, p99=  265.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   330742 msgs/s | put=   578786 (p50= 360.8us) | consume=   771754 (p50= 320.9us, p99=  414.9us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   200863 msgs/s | put=   548112 (p50= 385.9us) | consume=   317050 (p50= 722.2us, p99= 1626.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1061553 msgs/s | put=  2799305 (p50=  86.9us) | consume=  1710031 (p50= 319.4us, p99= 4224.0us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   209954 msgs/s | put=   541647 (p50= 366.0us) | consume=   342850 (p50=2724.6us, p99= 4798.5us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   284809 msgs/s | put=   647006 (p50=  93.5us) | consume=   508765 (p50= 102.6us, p99=  144.7us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   207658 msgs/s | put=   642391 (p50=  93.5us) | consume=   306849 (p50= 182.0us, p99=  290.9us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   106566 msgs/s | put=   200359 (p50= 278.9us) | consume=   227646 (p50= 272.4us, p99=  404.6us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    82267 msgs/s | put=   199283 (p50= 276.8us) | consume=   140105 (p50= 432.1us, p99=  892.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   350804 msgs/s | put=   650364 (p50=  93.0us) | consume=   761618 (p50= 256.8us, p99= 2238.5us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   106005 msgs/s | put=   205866 (p50= 266.9us) | consume=   218531 (p50= 921.8us, p99= 5747.5us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   506930 msgs/s | put=  1451398 (p50= 164.5us) | consume=   779017 (p50= 194.5us, p99=  348.9us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   428853 msgs/s | put=  1414069 (p50= 178.7us) | consume=   615528 (p50= 286.6us, p99=  448.2us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   172001 msgs/s | put=   284387 (p50= 711.9us) | consume=   435238 (p50= 573.4us, p99= 1045.6us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   132667 msgs/s | put=   305731 (p50= 681.4us) | consume=   234366 (p50=1007.7us, p99= 1899.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   596969 msgs/s | put=  1182497 (p50= 182.3us) | consume=  1205604 (p50= 465.6us, p99= 3273.4us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   134797 msgs/s | put=   288955 (p50= 797.7us) | consume=   252665 (p50=3894.8us, p99= 5916.7us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 51.17s
```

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


#### Trial, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/b1531414b1d74cb8/out/comparator_bench-b1531414b1d74cb8)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              47189 ops/s     op p50=   20.6us  p99=    35.5us
  valkey SET      (64B, 1c, P=1, mem)                              37553 ops/s     op p50=   26.0us  p99=    43.1us
  rvisor DictGet  (64B, 1c, P=1, mem)                              48596 ops/s     op p50=   20.0us  p99=    36.4us
  valkey GET      (64B, 1c, P=1, mem)                              37726 ops/s     op p50=   25.9us  p99=    43.9us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1295699 ops/s     wave p50=   48.1us  p99=    70.5us
  valkey SET      (64B, 1c, P=64, mem)                            992112 ops/s     wave p50=   62.9us  p99=    90.3us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1602090 ops/s     wave p50=   38.7us  p99=    62.1us
  valkey GET      (64B, 1c, P=64, mem)                           1133909 ops/s     wave p50=   55.0us  p99=    80.4us
  rvisor DictPut  (64B, 16c, P=1, mem)                            192460 ops/s     op p50=   59.7us  p99=   172.1us
  valkey SET      (64B, 16c, P=1, mem)                            113671 ops/s     op p50=  135.6us  p99=   247.3us
  rvisor DictGet  (64B, 16c, P=1, mem)                            193144 ops/s     op p50=   51.0us  p99=   190.4us
  valkey GET      (64B, 16c, P=1, mem)                            112994 ops/s     op p50=  137.4us  p99=   243.7us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1514826 ops/s     wave p50=  143.2us  p99=   360.6us
  valkey SET      (64B, 16c, P=16, mem)                           944031 ops/s     wave p50=  249.7us  p99=   469.9us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2122243 ops/s     wave p50=   99.5us  p99=   207.8us
  valkey GET      (64B, 16c, P=16, mem)                          1118298 ops/s     wave p50=  221.7us  p99=   419.1us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            46875 ops/s     op p50=   20.6us  p99=    38.4us
  valkey SET      (1024B, 1c, P=1, mem)                            37012 ops/s     op p50=   26.5us  p99=    43.6us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            47827 ops/s     op p50=   20.3us  p99=    37.4us
  valkey GET      (1024B, 1c, P=1, mem)                            44445 ops/s     op p50=   21.8us  p99=    39.2us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1009860 ops/s     wave p50=   61.7us  p99=    85.5us
  valkey SET      (1024B, 1c, P=64, mem)                          584585 ops/s     wave p50=  111.6us  p99=   138.3us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1208184 ops/s     wave p50=   51.0us  p99=    76.8us
  valkey GET      (1024B, 1c, P=64, mem)                          942736 ops/s     wave p50=   66.1us  p99=    92.9us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          198706 ops/s     op p50=   51.0us  p99=   221.3us
  valkey SET      (1024B, 16c, P=1, mem)                          110670 ops/s     op p50=  138.8us  p99=   252.4us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          190045 ops/s     op p50=   61.9us  p99=   166.4us
  valkey GET      (1024B, 16c, P=1, mem)                          109682 ops/s     op p50=  140.6us  p99=   258.1us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1332465 ops/s     wave p50=  149.5us  p99=   451.6us
  valkey SET      (1024B, 16c, P=16, mem)                         785868 ops/s     wave p50=  297.3us  p99=   556.8us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        1955909 ops/s     wave p50=  103.3us  p99=   275.1us
  valkey GET      (1024B, 16c, P=16, mem)                         817654 ops/s     wave p50=  296.9us  p99=   547.6us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1686961 keys/s    batch p50=   36.7us  p99=    59.5us
  valkey MSET     (64B, 1c, B=64, mem)                           1674803 keys/s    batch p50=   36.7us  p99=    61.6us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2148802 keys/s    batch p50=   28.5us  p99=    48.5us
  valkey MGET     (64B, 1c, B=64, mem)                           1691095 keys/s    batch p50=   36.9us  p99=    59.4us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2780074 keys/s    batch p50=  359.3us  p99=  1409.1us
  valkey MSET     (64B, 16c, B=64, mem)                          3079569 keys/s    batch p50=  303.7us  p99=   573.9us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8179509 keys/s    batch p50=   89.0us  p99=   285.7us
  valkey MGET     (64B, 16c, B=64, mem)                          3774763 keys/s    batch p50=  252.5us  p99=   414.8us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1163345 keys/s    batch p50=   53.5us  p99=    79.8us
  valkey MSET     (1024B, 1c, B=64, mem)                         1147079 keys/s    batch p50=   54.2us  p99=    80.4us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1340834 keys/s    batch p50=   46.5us  p99=    68.7us
  valkey MGET     (1024B, 1c, B=64, mem)                         1320003 keys/s    batch p50=   47.3us  p99=    73.8us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2010722 keys/s    batch p50=  444.8us  p99=  1877.4us
  valkey MSET     (1024B, 16c, B=64, mem)                        1550555 keys/s    batch p50=  663.1us  p99=   725.0us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3333068 keys/s    batch p50=  262.9us  p99=   609.1us
  valkey MGET     (1024B, 16c, B=64, mem)                        1895537 keys/s    batch p50=  524.8us  p99=   765.2us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    47549 ops/s     op p50=   20.4us  p99=    36.6us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     43672 ops/s     op p50=   21.5us  p99=    38.6us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     6440 ops/s     op p50=  151.3us  p99=   197.4us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    44037 ops/s     op p50=   22.0us  p99=    41.2us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                6737 ops/s     op p50=  145.1us  p99=   201.6us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  217037 ops/s     op p50=   68.6us  p99=   141.6us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   143737 ops/s     op p50=   98.5us  p99=   320.4us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   50807 ops/s     op p50=  300.7us  p99=   500.4us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  112794 ops/s     op p50=  136.8us  p99=   249.6us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              49997 ops/s     op p50=  289.3us  p99=   506.1us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1275630 keys/s    batch p50=  786.1us  p99=  1031.1us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1351801 keys/s    batch p50=  666.8us  p99=  1295.9us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 47333 ops/s     op p50=   20.1us  p99=    38.1us
  valkey INCRBY     (1c, P=1, mem)                                 44495 ops/s     op p50=   21.8us  p99=    41.0us
  rvisor CounterAdd (1c, P=64, mem)                              1833440 ops/s     wave p50=   34.1us  p99=    55.6us
  valkey INCRBY     (1c, P=64, mem)                              1157574 ops/s     wave p50=   53.4us  p99=    80.5us
  rvisor CounterAdd (16c, P=1, mem)                               211608 ops/s     op p50=   53.7us  p99=   161.4us
  valkey INCRBY     (16c, P=1, mem)                               116812 ops/s     op p50=  132.5us  p99=   239.0us
  rvisor CounterAdd (16c, P=16, mem)                             2486782 ops/s     wave p50=   71.7us  p99=   230.9us
  valkey INCRBY     (16c, P=16, mem)                             1084517 ops/s     wave p50=  219.0us  p99=   415.4us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        6210 ops/s     op p50=  156.5us  p99=   231.2us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   7192 ops/s     op p50=  136.7us  p99=   162.7us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      56952 ops/s     op p50=  261.2us  p99=   382.0us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 54601 ops/s     op p50=  262.2us  p99=   496.0us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    561112 ops/s     wave p50=  440.7us  p99=   584.4us
  valkey INCRBY     (16c, P=16, appendfsync=always)               434371 ops/s     wave p50=  498.2us  p99=   952.5us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             48498 ops/s     op p50=   19.9us  p99=    36.9us
  valkey Lua EVAL bound (1c, P=1, mem)                             31059 ops/s     op p50=   32.0us  p99=    53.3us
  rvisor BoundedCounter (16c, P=1, mem)                           226302 ops/s     op p50=   58.8us  p99=   148.6us
  valkey Lua EVAL bound (16c, P=1, mem)                            77721 ops/s     op p50=  193.2us  p99=   369.0us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   13714 cycles/s  cycle p50=   71.3us  p99=    95.3us
  rvisor Lock (1c, WAL buffered)                                   14696 cycles/s  cycle p50=   64.5us  p99=    97.0us
  rvisor Lock (1c, WAL fdatasync)                                   2781 cycles/s  cycle p50=  353.0us  p99=   413.6us
  valkey Lock (1c, appendonly=no)                                  13287 cycles/s  cycle p50=   72.7us  p99=   106.9us
  valkey Lock (1c, appendfsync=always)                              3152 cycles/s  cycle p50=  309.8us  p99=   358.5us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  70809 cycles/s  cycle p50=  214.1us  p99=   361.1us
  rvisor Lock (16c, WAL buffered)                                  64944 cycles/s  cycle p50=  235.3us  p99=   406.4us
  rvisor Lock (16c, WAL fdatasync)                                 22762 cycles/s  cycle p50=  687.3us  p99=   819.5us
  valkey Lock (16c, appendonly=no)                                 33389 cycles/s  cycle p50=  469.8us  p99=   641.2us
  valkey Lock (16c, appendfsync=always)                            16745 cycles/s  cycle p50=  903.4us  p99=  1358.0us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2031765 msgs/s (  124.0 MiB/s)  batch p50=   30.7us  p99=    48.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 878892 msgs/s (   53.6 MiB/s)  batch p50=   70.0us  p99=   108.2us
  nats JS Memory pub  (bounded stream, pipelined)                 374037 msgs/s (   22.8 MiB/s)  batch p50=  146.7us  p99=   655.0us
  rvisor Ring append  (WAL buffered, durable=true)               1626102 msgs/s (   99.2 MiB/s)  batch p50=   38.4us  p99=    67.8us
  nats JS File pub    (default sync=2m, buffered)                 298663 msgs/s (   18.2 MiB/s)  batch p50=  202.5us  p99=   540.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               321517 msgs/s (   19.6 MiB/s)  batch p50=  195.3us  p99=   222.7us
  nats JS File pub    (sync_interval=always fsync)                  8770 msgs/s (    0.5 MiB/s)  batch p50= 7273.5us  p99=  7283.1us
  rvisor Ring fetch   (mem, durable=false)                       2238912 msgs/s (  136.7 MiB/s)  batch p50=   27.1us  p99=    41.3us
  nats JS Memory pull (ack_policy=none)                           463827 msgs/s (   28.3 MiB/s)  batch p50=  127.3us  p99=   282.4us
  rvisor Ring fetch   (WAL buffered)                             2320427 msgs/s (  141.6 MiB/s)  batch p50=   26.6us  p99=    43.7us
  nats JS File pull   (default sync=2m)                           388753 msgs/s (   23.7 MiB/s)  batch p50=  150.2us  p99=   215.8us
  rvisor Ring fetch   (WAL fdatasync)                            2236631 msgs/s (  136.5 MiB/s)  batch p50=   26.9us  p99=    36.0us
  nats JS File pull   (sync_interval=always)                      315582 msgs/s (   19.3 MiB/s)  batch p50=  161.0us  p99=   249.0us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5710681 msgs/s (  348.6 MiB/s)  batch p50=   36.3us  p99=    75.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1679699 msgs/s (  102.5 MiB/s)  batch p50=  148.5us  p99=   192.5us
  nats JS Memory pub  (bounded stream, pipelined)                 479967 msgs/s (   29.3 MiB/s)  batch p50=  431.2us  p99=  1414.6us
  rvisor Ring append  (WAL buffered, durable=true)               3863647 msgs/s (  235.8 MiB/s)  batch p50=   55.7us  p99=   167.9us
  nats JS File pub    (default sync=2m, buffered)                 363157 msgs/s (   22.2 MiB/s)  batch p50=  673.2us  p99=  1269.1us
  rvisor Ring append  (WAL fdatasync, durable=true)              1053560 msgs/s (   64.3 MiB/s)  batch p50=  234.3us  p99=   274.2us
  nats JS File pub    (sync_interval=always fsync)                  8149 msgs/s (    0.5 MiB/s)  batch p50=30670.7us  p99= 30670.7us
  rvisor Ring fetch   (mem, durable=false)                       6484599 msgs/s (  395.8 MiB/s)  batch p50=   35.1us  p99=    61.4us
  nats JS Memory pull (ack_policy=none)                           714181 msgs/s (   43.6 MiB/s)  batch p50=  336.2us  p99=   953.3us
  rvisor Ring fetch   (WAL buffered)                             6234925 msgs/s (  380.5 MiB/s)  batch p50=   36.5us  p99=    53.5us
  nats JS File pull   (default sync=2m)                           568162 msgs/s (   34.7 MiB/s)  batch p50=  404.1us  p99=   834.7us
  rvisor Ring fetch   (WAL fdatasync)                            6351771 msgs/s (  387.7 MiB/s)  batch p50=   35.0us  p99=    54.7us
  nats JS File pull   (sync_interval=always)                      514356 msgs/s (   31.4 MiB/s)  batch p50=  422.9us  p99=   422.9us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       6951761 msgs/s (  424.3 MiB/s)  batch p50=   97.4us  p99=   472.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1851424 msgs/s (  113.0 MiB/s)  batch p50=  520.4us  p99=   600.3us
  nats JS Memory pub  (bounded stream, pipelined)                 503917 msgs/s (   30.8 MiB/s)  batch p50= 1670.3us  p99=  3137.4us
  rvisor Ring append  (WAL buffered, durable=true)               7033314 msgs/s (  429.3 MiB/s)  batch p50=  129.2us  p99=   188.9us
  nats JS File pub    (default sync=2m, buffered)                 371616 msgs/s (   22.7 MiB/s)  batch p50= 2446.9us  p99=  3319.4us
  rvisor Ring append  (WAL fdatasync, durable=true)              2585622 msgs/s (  157.8 MiB/s)  batch p50=  374.9us  p99=   552.5us
  nats JS File pub    (sync_interval=always fsync)                  8647 msgs/s (    0.5 MiB/s)  batch p50=118421.6us  p99=118421.6us
  rvisor Ring fetch   (mem, durable=false)                       9572979 msgs/s (  584.3 MiB/s)  batch p50=   84.4us  p99=   111.1us
  nats JS Memory pull (ack_policy=none)                           772030 msgs/s (   47.1 MiB/s)  batch p50= 1232.7us  p99=  1774.7us
  rvisor Ring fetch   (WAL buffered)                             9655419 msgs/s (  589.3 MiB/s)  batch p50=   88.3us  p99=    91.7us
  nats JS File pull   (default sync=2m)                           646370 msgs/s (   39.5 MiB/s)  batch p50= 1395.9us  p99=  1803.7us
  rvisor Ring fetch   (WAL fdatasync)                            9823340 msgs/s (  599.6 MiB/s)  batch p50=   85.9us  p99=   117.0us
  nats JS File pull   (sync_interval=always)                      608777 msgs/s (   37.2 MiB/s)  batch p50= 1681.9us  p99=  1681.9us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1669047 msgs/s (  407.5 MiB/s)  batch p50=   35.4us  p99=    62.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 828488 msgs/s (  202.3 MiB/s)  batch p50=   74.2us  p99=   114.8us
  nats JS Memory pub  (bounded stream, pipelined)                 342900 msgs/s (   83.7 MiB/s)  batch p50=  163.0us  p99=   674.3us
  rvisor Ring append  (WAL buffered, durable=true)               1366550 msgs/s (  333.6 MiB/s)  batch p50=   42.9us  p99=    88.7us
  nats JS File pub    (default sync=2m, buffered)                 282064 msgs/s (   68.9 MiB/s)  batch p50=  213.5us  p99=   552.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               292777 msgs/s (   71.5 MiB/s)  batch p50=  215.0us  p99=   240.4us
  nats JS File pub    (sync_interval=always fsync)                  8410 msgs/s (    2.1 MiB/s)  batch p50= 7411.8us  p99=  7582.6us
  rvisor Ring fetch   (mem, durable=false)                       2076201 msgs/s (  506.9 MiB/s)  batch p50=   28.5us  p99=    49.9us
  nats JS Memory pull (ack_policy=none)                           371782 msgs/s (   90.8 MiB/s)  batch p50=  158.8us  p99=   231.8us
  rvisor Ring fetch   (WAL buffered)                             2117796 msgs/s (  517.0 MiB/s)  batch p50=   28.3us  p99=    45.2us
  nats JS File pull   (default sync=2m)                           327156 msgs/s (   79.9 MiB/s)  batch p50=  175.1us  p99=   222.6us
  rvisor Ring fetch   (WAL fdatasync)                            2159982 msgs/s (  527.3 MiB/s)  batch p50=   27.1us  p99=    35.2us
  nats JS File pull   (sync_interval=always)                      298845 msgs/s (   73.0 MiB/s)  batch p50=  189.0us  p99=   194.2us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3143817 msgs/s (  767.5 MiB/s)  batch p50=   73.2us  p99=   246.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                1257946 msgs/s (  307.1 MiB/s)  batch p50=  197.1us  p99=   242.0us
  nats JS Memory pub  (bounded stream, pipelined)                 428278 msgs/s (  104.6 MiB/s)  batch p50=  488.4us  p99=  1354.5us
  rvisor Ring append  (WAL buffered, durable=true)               2010453 msgs/s (  490.8 MiB/s)  batch p50=  119.6us  p99=   282.9us
  nats JS File pub    (default sync=2m, buffered)                 316759 msgs/s (   77.3 MiB/s)  batch p50=  728.0us  p99=  1305.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               767825 msgs/s (  187.5 MiB/s)  batch p50=  322.9us  p99=   388.4us
  nats JS File pub    (sync_interval=always fsync)                  8139 msgs/s (    2.0 MiB/s)  batch p50=30774.2us  p99= 30774.2us
  rvisor Ring fetch   (mem, durable=false)                       4346803 msgs/s ( 1061.2 MiB/s)  batch p50=   49.8us  p99=    94.5us
  nats JS Memory pull (ack_policy=none)                           635662 msgs/s (  155.2 MiB/s)  batch p50=  372.9us  p99=   458.4us
  rvisor Ring fetch   (WAL buffered)                             4393147 msgs/s ( 1072.5 MiB/s)  batch p50=   49.8us  p99=    80.0us
  nats JS File pull   (default sync=2m)                           447481 msgs/s (  109.2 MiB/s)  batch p50=  476.3us  p99=   935.5us
  rvisor Ring fetch   (WAL fdatasync)                            4329190 msgs/s ( 1056.9 MiB/s)  batch p50=   51.1us  p99=    77.0us
  nats JS File pull   (sync_interval=always)                      422726 msgs/s (  103.2 MiB/s)  batch p50=  479.0us  p99=   479.0us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4427190 msgs/s ( 1080.9 MiB/s)  batch p50=  200.6us  p99=   559.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                1570752 msgs/s (  383.5 MiB/s)  batch p50=  624.5us  p99=   841.9us
  nats JS Memory pub  (bounded stream, pipelined)                 535535 msgs/s (  130.7 MiB/s)  batch p50= 1555.3us  p99=  2689.8us
  rvisor Ring append  (WAL buffered, durable=true)               2638547 msgs/s (  644.2 MiB/s)  batch p50=  345.0us  p99=   579.1us
  nats JS File pub    (default sync=2m, buffered)                 382539 msgs/s (   93.4 MiB/s)  batch p50= 2529.2us  p99=  3137.7us
  rvisor Ring append  (WAL fdatasync, durable=true)              1424575 msgs/s (  347.8 MiB/s)  batch p50=  697.0us  p99=  1060.0us
  nats JS File pub    (sync_interval=always fsync)                  8424 msgs/s (    2.1 MiB/s)  batch p50=121556.9us  p99=121556.9us
  rvisor Ring fetch   (mem, durable=false)                       6456779 msgs/s ( 1576.4 MiB/s)  batch p50=  121.7us  p99=   147.2us
  nats JS Memory pull (ack_policy=none)                           726169 msgs/s (  177.3 MiB/s)  batch p50= 1267.9us  p99=  1930.4us
  rvisor Ring fetch   (WAL buffered)                             6570244 msgs/s ( 1604.1 MiB/s)  batch p50=  114.9us  p99=   150.9us
  nats JS File pull   (default sync=2m)                           551503 msgs/s (  134.6 MiB/s)  batch p50= 1515.7us  p99=  2338.1us
  rvisor Ring fetch   (WAL fdatasync)                            6613553 msgs/s ( 1614.6 MiB/s)  batch p50=  123.4us  p99=   155.8us
  nats JS File pull   (sync_interval=always)                      403636 msgs/s (   98.5 MiB/s)  batch p50= 2536.8us  p99=  2536.8us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        952539 msgs/s (  930.2 MiB/s)  batch p50=   63.6us  p99=   146.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 725517 msgs/s (  708.5 MiB/s)  batch p50=   87.1us  p99=   118.9us
  nats JS Memory pub  (bounded stream, pipelined)                 252939 msgs/s (  247.0 MiB/s)  batch p50=  218.3us  p99=   843.2us
  rvisor Ring append  (WAL buffered, durable=true)                548982 msgs/s (  536.1 MiB/s)  batch p50=  111.4us  p99=   204.2us
  nats JS File pub    (default sync=2m, buffered)                 206986 msgs/s (  202.1 MiB/s)  batch p50=  280.2us  p99=   763.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               177937 msgs/s (  173.8 MiB/s)  batch p50=  359.9us  p99=   402.8us
  nats JS File pub    (sync_interval=always fsync)                  7324 msgs/s (    7.2 MiB/s)  batch p50= 8644.7us  p99=  8742.8us
  rvisor Ring fetch   (mem, durable=false)                       1364038 msgs/s ( 1332.1 MiB/s)  batch p50=   44.0us  p99=    67.8us
  nats JS Memory pull (ack_policy=none)                           307494 msgs/s (  300.3 MiB/s)  batch p50=  197.7us  p99=   263.9us
  rvisor Ring fetch   (WAL buffered)                             1366928 msgs/s ( 1334.9 MiB/s)  batch p50=   43.9us  p99=    70.4us
  nats JS File pull   (default sync=2m)                           242726 msgs/s (  237.0 MiB/s)  batch p50=  221.1us  p99=   649.6us
  rvisor Ring fetch   (WAL fdatasync)                            1214030 msgs/s ( 1185.6 MiB/s)  batch p50=   47.4us  p99=    75.0us
  nats JS File pull   (sync_interval=always)                      154130 msgs/s (  150.5 MiB/s)  batch p50=  249.2us  p99=   251.8us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1468951 msgs/s ( 1434.5 MiB/s)  batch p50=  162.6us  p99=   335.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                1107335 msgs/s ( 1081.4 MiB/s)  batch p50=  232.4us  p99=   271.8us
  nats JS Memory pub  (bounded stream, pipelined)                 326082 msgs/s (  318.4 MiB/s)  batch p50=  688.2us  p99=  1687.2us
  rvisor Ring append  (WAL buffered, durable=true)                724147 msgs/s (  707.2 MiB/s)  batch p50=  344.8us  p99=   528.7us
  nats JS File pub    (default sync=2m, buffered)                 260842 msgs/s (  254.7 MiB/s)  batch p50=  895.0us  p99=  1726.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               378696 msgs/s (  369.8 MiB/s)  batch p50=  674.6us  p99=   771.7us
  nats JS File pub    (sync_interval=always fsync)                  7969 msgs/s (    7.8 MiB/s)  batch p50=31769.9us  p99= 31769.9us
  rvisor Ring fetch   (mem, durable=false)                       2267326 msgs/s ( 2214.2 MiB/s)  batch p50=  100.8us  p99=   141.4us
  nats JS Memory pull (ack_policy=none)                           498228 msgs/s (  486.6 MiB/s)  batch p50=  490.9us  p99=   599.2us
  rvisor Ring fetch   (WAL buffered)                             2378557 msgs/s ( 2322.8 MiB/s)  batch p50=   97.3us  p99=   127.4us
  nats JS File pull   (default sync=2m)                           377712 msgs/s (  368.9 MiB/s)  batch p50=  510.9us  p99=  2650.4us
  rvisor Ring fetch   (WAL fdatasync)                            2167462 msgs/s ( 2116.7 MiB/s)  batch p50=   97.8us  p99=   159.2us
  nats JS File pull   (sync_interval=always)                      218987 msgs/s (  213.9 MiB/s)  batch p50=  523.4us  p99=   523.4us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1525292 msgs/s ( 1489.5 MiB/s)  batch p50=  634.9us  p99=   797.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1379215 msgs/s ( 1346.9 MiB/s)  batch p50=  729.9us  p99=   831.8us
  nats JS Memory pub  (bounded stream, pipelined)                 392943 msgs/s (  383.7 MiB/s)  batch p50= 2440.1us  p99=  3537.4us
  rvisor Ring append  (WAL buffered, durable=true)                745094 msgs/s (  727.6 MiB/s)  batch p50= 1322.9us  p99=  1624.4us
  nats JS File pub    (default sync=2m, buffered)                 309291 msgs/s (  302.0 MiB/s)  batch p50= 3058.7us  p99=  4077.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               503881 msgs/s (  492.1 MiB/s)  batch p50= 1999.9us  p99=  2394.1us
  nats JS File pub    (sync_interval=always fsync)                  7871 msgs/s (    7.7 MiB/s)  batch p50=130090.5us  p99=130090.5us
  rvisor Ring fetch   (mem, durable=false)                       2267756 msgs/s ( 2214.6 MiB/s)  batch p50=  376.5us  p99=   486.0us
  nats JS Memory pull (ack_policy=none)                           574074 msgs/s (  560.6 MiB/s)  batch p50= 1576.3us  p99=  2693.2us
  rvisor Ring fetch   (WAL buffered)                             2113844 msgs/s ( 2064.3 MiB/s)  batch p50=  387.7us  p99=   491.1us
  nats JS File pull   (default sync=2m)                           422945 msgs/s (  413.0 MiB/s)  batch p50= 1716.8us  p99=  4088.6us
  rvisor Ring fetch   (WAL fdatasync)                            2183261 msgs/s ( 2132.1 MiB/s)  batch p50=  413.9us  p99=   537.4us
  nats JS File pull   (sync_interval=always)                      343156 msgs/s (  335.1 MiB/s)  batch p50= 2983.6us  p99=  2983.6us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        376582 msgs/s ( 1471.0 MiB/s)  batch p50=  162.1us  p99=   246.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                 426176 msgs/s ( 1664.8 MiB/s)  batch p50=  139.4us  p99=   196.3us
  nats JS Memory pub  (bounded stream, pipelined)                 147795 msgs/s (  577.3 MiB/s)  batch p50=  375.0us  p99=  1040.1us
  rvisor Ring append  (WAL buffered, durable=true)                180693 msgs/s (  705.8 MiB/s)  batch p50=  349.9us  p99=   397.5us
  nats JS File pub    (default sync=2m, buffered)                 116424 msgs/s (  454.8 MiB/s)  batch p50=  452.9us  p99=  1208.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                95869 msgs/s (  374.5 MiB/s)  batch p50=  665.9us  p99=   697.6us
  nats JS File pub    (sync_interval=always fsync)                  6444 msgs/s (   25.2 MiB/s)  batch p50= 9944.7us  p99=  9959.6us
  rvisor Ring fetch   (mem, durable=false)                        547334 msgs/s ( 2138.0 MiB/s)  batch p50=  111.3us  p99=   141.7us
  nats JS Memory pull (ack_policy=none)                           199377 msgs/s (  778.8 MiB/s)  batch p50=  290.9us  p99=   421.1us
  rvisor Ring fetch   (WAL buffered)                              623294 msgs/s ( 2434.7 MiB/s)  batch p50=   92.7us  p99=   150.5us
  nats JS File pull   (default sync=2m)                           157158 msgs/s (  613.9 MiB/s)  batch p50=  293.2us  p99=  1725.7us
  rvisor Ring fetch   (WAL fdatasync)                             528752 msgs/s ( 2065.4 MiB/s)  batch p50=  111.1us  p99=   150.9us
  nats JS File pull   (sync_interval=always)                      123780 msgs/s (  483.5 MiB/s)  batch p50=  283.8us  p99=   318.0us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        421244 msgs/s ( 1645.5 MiB/s)  batch p50=  596.7us  p99=   684.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 520049 msgs/s ( 2031.4 MiB/s)  batch p50=  468.5us  p99=   658.1us
  nats JS Memory pub  (bounded stream, pipelined)                 185412 msgs/s (  724.3 MiB/s)  batch p50= 1376.1us  p99=  2130.0us
  rvisor Ring append  (WAL buffered, durable=true)                197113 msgs/s (  770.0 MiB/s)  batch p50= 1283.8us  p99=  1394.0us
  nats JS File pub    (default sync=2m, buffered)                 152397 msgs/s (  595.3 MiB/s)  batch p50= 1447.7us  p99=  2461.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               131248 msgs/s (  512.7 MiB/s)  batch p50= 1945.2us  p99=  2003.2us
  nats JS File pub    (sync_interval=always fsync)                  6242 msgs/s (   24.4 MiB/s)  batch p50=40528.1us  p99= 40528.1us
  rvisor Ring fetch   (mem, durable=false)                        626285 msgs/s ( 2446.4 MiB/s)  batch p50=  359.5us  p99=   524.2us
  nats JS Memory pull (ack_policy=none)                           292018 msgs/s ( 1140.7 MiB/s)  batch p50=  745.3us  p99=  1213.4us
  rvisor Ring fetch   (WAL buffered)                              632791 msgs/s ( 2471.8 MiB/s)  batch p50=  376.8us  p99=   452.0us
  nats JS File pull   (default sync=2m)                           226359 msgs/s (  884.2 MiB/s)  batch p50=  740.0us  p99=  2241.4us
  rvisor Ring fetch   (WAL fdatasync)                             638879 msgs/s ( 2495.6 MiB/s)  batch p50=  370.4us  p99=   454.7us
  nats JS File pull   (sync_interval=always)                      116982 msgs/s (  457.0 MiB/s)  batch p50= 1837.3us  p99=  1837.3us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        386973 msgs/s ( 1511.6 MiB/s)  batch p50= 2643.4us  p99=  2689.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 544824 msgs/s ( 2128.2 MiB/s)  batch p50= 1799.0us  p99=  1873.4us
  nats JS Memory pub  (bounded stream, pipelined)                 208556 msgs/s (  814.7 MiB/s)  batch p50= 4672.8us  p99=  6531.0us
  rvisor Ring append  (WAL buffered, durable=true)                179470 msgs/s (  701.1 MiB/s)  batch p50= 5701.9us  p99=  5731.9us
  nats JS File pub    (default sync=2m, buffered)                 171968 msgs/s (  671.8 MiB/s)  batch p50= 5889.0us  p99=  6469.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               127267 msgs/s (  497.1 MiB/s)  batch p50= 8086.4us  p99=  8210.1us
  nats JS File pub    (sync_interval=always fsync)                  6212 msgs/s (   24.3 MiB/s)  batch p50=164838.1us  p99=164838.1us
  rvisor Ring fetch   (mem, durable=false)                        488330 msgs/s ( 1907.5 MiB/s)  batch p50= 1487.7us  p99=  1925.8us
  nats JS Memory pull (ack_policy=none)                           311172 msgs/s ( 1215.5 MiB/s)  batch p50= 2836.6us  p99=  4557.5us
  rvisor Ring fetch   (WAL buffered)                              462311 msgs/s ( 1805.9 MiB/s)  batch p50= 1428.9us  p99=  2235.6us
  nats JS File pull   (default sync=2m)                           203219 msgs/s (  793.8 MiB/s)  batch p50= 4058.7us  p99=  8319.7us
  rvisor Ring fetch   (WAL fdatasync)                             582238 msgs/s ( 2274.4 MiB/s)  batch p50= 1582.0us  p99=  2043.2us
  nats JS File pull   (sync_interval=always)                      127066 msgs/s (  496.4 MiB/s)  batch p50= 8058.5us  p99=  8058.5us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                12069045 msgs/s (  736.6 MiB/s)  wave p50=  635.4us  p99=  1299.5us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2345273 msgs/s ( 2290.3 MiB/s)  wave p50=  596.2us  p99=  1461.1us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   928642 msgs/s | put=  2385815 (p50=  26.0us) | consume=  1520456 (p50=  28.5us, p99=   45.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   655120 msgs/s | put=  2413563 (p50=  25.9us) | consume=   899189 (p50=  58.0us, p99=   80.6us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   191040 msgs/s | put=   334238 (p50= 164.3us) | consume=   445908 (p50= 136.8us, p99=  370.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   123897 msgs/s | put=   361080 (p50= 150.2us) | consume=   188617 (p50= 314.2us, p99=  935.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   883979 msgs/s | put=  2400997 (p50=  25.9us) | consume=  1399080 (p50= 127.5us, p99= 3089.4us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   116384 msgs/s | put=   330369 (p50= 167.3us) | consume=   179684 (p50=1357.9us, p99= 2737.3us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2080985 msgs/s | put=  7640672 (p50=  31.9us) | consume=  2859896 (p50=  42.4us, p99=   62.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1519403 msgs/s | put=  7601927 (p50=  31.9us) | consume=  1898946 (p50=  87.1us, p99=  117.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   252047 msgs/s | put=   417799 (p50= 510.7us) | consume=   635319 (p50= 350.4us, p99=  974.5us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   152102 msgs/s | put=   409427 (p50= 506.1us) | consume=   242008 (p50= 955.8us, p99= 2415.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1546465 msgs/s | put=  7668251 (p50=  31.7us) | consume=  1937128 (p50= 346.0us, p99= 3104.1us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   121433 msgs/s | put=   416184 (p50= 518.0us) | consume=   171461 (p50=5743.4us, p99=10114.6us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   494398 msgs/s | put=  1378219 (p50=  44.0us) | consume=   770958 (p50=  48.7us, p99=   72.4us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   415696 msgs/s | put=  1452310 (p50=  42.2us) | consume=   582396 (p50=  73.7us, p99=  102.7us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   120032 msgs/s | put=   209156 (p50= 260.9us) | consume=   281690 (p50= 211.2us, p99=  545.6us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    92152 msgs/s | put=   225148 (p50= 247.2us) | consume=   156003 (p50= 378.8us, p99= 1106.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   514005 msgs/s | put=  1439440 (p50=  42.5us) | consume=   799495 (p50= 184.3us, p99= 4377.8us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    95055 msgs/s | put=   208383 (p50= 274.9us) | consume=   174782 (p50=1396.1us, p99= 2471.7us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   902081 msgs/s | put=  3168058 (p50=  76.8us) | consume=  1261197 (p50= 125.5us, p99=  178.7us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   751473 msgs/s | put=  3335604 (p50=  75.9us) | consume=   970004 (p50= 184.5us, p99=  218.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   175238 msgs/s | put=   288651 (p50= 759.9us) | consume=   446001 (p50= 524.4us, p99= 1406.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   122846 msgs/s | put=   279083 (p50= 796.0us) | consume=   219436 (p50=1043.1us, p99= 2125.6us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   921031 msgs/s | put=  3138622 (p50=  77.5us) | consume=  1303562 (p50= 488.9us, p99= 2571.1us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   109917 msgs/s | put=   280045 (p50= 790.7us) | consume=   180931 (p50=5232.2us, p99= 8187.4us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 17.15s
```

#### Trial, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/b1531414b1d74cb8/out/comparator_bench-b1531414b1d74cb8)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              48299 ops/s     op p50=   20.1us  p99=    36.5us
  valkey SET      (64B, 1c, P=1, mem)                              42065 ops/s     op p50=   22.9us  p99=    42.8us
  rvisor DictGet  (64B, 1c, P=1, mem)                              44205 ops/s     op p50=   21.6us  p99=    41.2us
  valkey GET      (64B, 1c, P=1, mem)                              37490 ops/s     op p50=   26.1us  p99=    42.4us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1314357 ops/s     wave p50=   47.6us  p99=    71.1us
  valkey SET      (64B, 1c, P=64, mem)                           1051647 ops/s     wave p50=   58.9us  p99=    86.2us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1714006 ops/s     wave p50=   36.1us  p99=    57.8us
  valkey GET      (64B, 1c, P=64, mem)                           1223505 ops/s     wave p50=   50.3us  p99=    75.0us
  rvisor DictPut  (64B, 16c, P=1, mem)                            211489 ops/s     op p50=   63.6us  p99=   145.0us
  valkey SET      (64B, 16c, P=1, mem)                            113665 ops/s     op p50=  135.3us  p99=   251.7us
  rvisor DictGet  (64B, 16c, P=1, mem)                            227372 ops/s     op p50=   49.0us  p99=   170.2us
  valkey GET      (64B, 16c, P=1, mem)                            116865 ops/s     op p50=  132.2us  p99=   241.8us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1478047 ops/s     wave p50=  138.6us  p99=   371.4us
  valkey SET      (64B, 16c, P=16, mem)                           953706 ops/s     wave p50=  251.3us  p99=   466.2us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2340821 ops/s     wave p50=   76.8us  p99=   233.4us
  valkey GET      (64B, 16c, P=16, mem)                          1067466 ops/s     wave p50=  222.1us  p99=   419.8us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            48304 ops/s     op p50=   20.1us  p99=    36.4us
  valkey SET      (1024B, 1c, P=1, mem)                            37284 ops/s     op p50=   26.2us  p99=    42.1us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            45908 ops/s     op p50=   20.4us  p99=    37.7us
  valkey GET      (1024B, 1c, P=1, mem)                            44093 ops/s     op p50=   21.8us  p99=    41.1us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1011013 ops/s     wave p50=   61.6us  p99=    84.5us
  valkey SET      (1024B, 1c, P=64, mem)                          667857 ops/s     wave p50=   92.3us  p99=   123.9us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1263934 ops/s     wave p50=   49.3us  p99=    72.7us
  valkey GET      (1024B, 1c, P=64, mem)                          950700 ops/s     wave p50=   65.1us  p99=    91.7us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          216326 ops/s     op p50=   68.4us  p99=   147.5us
  valkey SET      (1024B, 16c, P=1, mem)                          109969 ops/s     op p50=  140.0us  p99=   253.8us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          215011 ops/s     op p50=   63.1us  p99=   158.2us
  valkey GET      (1024B, 16c, P=1, mem)                          110252 ops/s     op p50=  140.3us  p99=   247.6us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1366882 ops/s     wave p50=  148.7us  p99=   421.9us
  valkey SET      (1024B, 16c, P=16, mem)                         775956 ops/s     wave p50=  304.1us  p99=   567.9us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2021554 ops/s     wave p50=   82.6us  p99=   337.3us
  valkey GET      (1024B, 16c, P=16, mem)                         824071 ops/s     wave p50=  296.1us  p99=   548.5us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1649301 keys/s    batch p50=   38.2us  p99=    59.5us
  valkey MSET     (64B, 1c, B=64, mem)                           1554243 keys/s    batch p50=   40.2us  p99=    64.3us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2121857 keys/s    batch p50=   28.8us  p99=    47.2us
  valkey MGET     (64B, 1c, B=64, mem)                           1891666 keys/s    batch p50=   32.7us  p99=    52.8us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2802197 keys/s    batch p50=  370.0us  p99=  1371.0us
  valkey MSET     (64B, 16c, B=64, mem)                          3050002 keys/s    batch p50=  305.0us  p99=   571.6us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8077156 keys/s    batch p50=   91.5us  p99=   298.2us
  valkey MGET     (64B, 16c, B=64, mem)                          3800748 keys/s    batch p50=  251.1us  p99=   415.7us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1155942 keys/s    batch p50=   53.5us  p99=    85.3us
  valkey MSET     (1024B, 1c, B=64, mem)                         1127643 keys/s    batch p50=   55.1us  p99=    82.9us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1310266 keys/s    batch p50=   47.0us  p99=    73.1us
  valkey MGET     (1024B, 1c, B=64, mem)                         1302331 keys/s    batch p50=   47.9us  p99=    71.7us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2020529 keys/s    batch p50=  444.2us  p99=  1988.8us
  valkey MSET     (1024B, 16c, B=64, mem)                        1562921 keys/s    batch p50=  657.9us  p99=   717.9us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3228267 keys/s    batch p50=  213.5us  p99=   689.3us
  valkey MGET     (1024B, 16c, B=64, mem)                        1903654 keys/s    batch p50=  523.4us  p99=   758.6us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    41606 ops/s     op p50=   23.6us  p99=    38.4us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     45547 ops/s     op p50=   21.2us  p99=    41.8us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     6279 ops/s     op p50=  153.6us  p99=   211.2us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    43549 ops/s     op p50=   21.9us  p99=    42.0us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                6905 ops/s     op p50=  138.3us  p99=   197.1us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  209820 ops/s     op p50=   66.2us  p99=   161.4us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   152091 ops/s     op p50=   93.8us  p99=   284.1us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   54094 ops/s     op p50=  282.6us  p99=   483.6us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  113641 ops/s     op p50=  135.8us  p99=   248.2us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              50713 ops/s     op p50=  285.8us  p99=   548.5us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1270666 keys/s    batch p50=  779.6us  p99=  1036.5us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1377468 keys/s    batch p50=  717.3us  p99=  1253.0us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 44375 ops/s     op p50=   23.0us  p99=    37.7us
  valkey INCRBY     (1c, P=1, mem)                                 37352 ops/s     op p50=   26.1us  p99=    44.7us
  rvisor CounterAdd (1c, P=64, mem)                              1867162 ops/s     wave p50=   32.8us  p99=    58.7us
  valkey INCRBY     (1c, P=64, mem)                              1144023 ops/s     wave p50=   54.6us  p99=    79.1us
  rvisor CounterAdd (16c, P=1, mem)                               216887 ops/s     op p50=   57.3us  p99=   148.5us
  valkey INCRBY     (16c, P=1, mem)                               116065 ops/s     op p50=  133.3us  p99=   239.7us
  rvisor CounterAdd (16c, P=16, mem)                             2584277 ops/s     wave p50=   82.8us  p99=   209.4us
  valkey INCRBY     (16c, P=16, mem)                             1074449 ops/s     wave p50=  222.0us  p99=   418.9us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        6268 ops/s     op p50=  155.3us  p99=   200.3us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   6984 ops/s     op p50=  140.5us  p99=   163.2us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      56913 ops/s     op p50=  268.8us  p99=   379.8us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 52657 ops/s     op p50=  271.5us  p99=   537.0us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    562771 ops/s     wave p50=  449.8us  p99=   610.2us
  valkey INCRBY     (16c, P=16, appendfsync=always)               419915 ops/s     wave p50=  522.2us  p99=   955.4us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             47621 ops/s     op p50=   20.2us  p99=    39.0us
  valkey Lua EVAL bound (1c, P=1, mem)                             30215 ops/s     op p50=   32.2us  p99=    55.6us
  rvisor BoundedCounter (16c, P=1, mem)                           209576 ops/s     op p50=   57.1us  p99=   157.4us
  valkey Lua EVAL bound (16c, P=1, mem)                            77046 ops/s     op p50=  195.7us  p99=   361.7us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   15743 cycles/s  cycle p50=   60.9us  p99=    87.6us
  rvisor Lock (1c, WAL buffered)                                   13781 cycles/s  cycle p50=   73.3us  p99=   102.1us
  rvisor Lock (1c, WAL fdatasync)                                   2961 cycles/s  cycle p50=  333.2us  p99=   376.8us
  valkey Lock (1c, appendonly=no)                                  13856 cycles/s  cycle p50=   69.7us  p99=    97.9us
  valkey Lock (1c, appendfsync=always)                              3115 cycles/s  cycle p50=  315.2us  p99=   356.8us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  69004 cycles/s  cycle p50=  213.2us  p99=   389.7us
  rvisor Lock (16c, WAL buffered)                                  65664 cycles/s  cycle p50=  234.4us  p99=   387.4us
  rvisor Lock (16c, WAL fdatasync)                                 24869 cycles/s  cycle p50=  624.5us  p99=   787.6us
  valkey Lock (16c, appendonly=no)                                 33559 cycles/s  cycle p50=  466.8us  p99=   639.0us
  valkey Lock (16c, appendfsync=always)                            16752 cycles/s  cycle p50=  889.8us  p99=  1309.1us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2107307 msgs/s (  128.6 MiB/s)  batch p50=   30.3us  p99=    55.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 922024 msgs/s (   56.3 MiB/s)  batch p50=   66.7us  p99=   103.6us
  nats JS Memory pub  (bounded stream, pipelined)                 369070 msgs/s (   22.5 MiB/s)  batch p50=  150.4us  p99=   720.9us
  rvisor Ring append  (WAL buffered, durable=true)               1932215 msgs/s (  117.9 MiB/s)  batch p50=   31.8us  p99=    51.4us
  nats JS File pub    (default sync=2m, buffered)                 297918 msgs/s (   18.2 MiB/s)  batch p50=  206.1us  p99=   532.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               312114 msgs/s (   19.0 MiB/s)  batch p50=  198.1us  p99=   219.2us
  nats JS File pub    (sync_interval=always fsync)                  8379 msgs/s (    0.5 MiB/s)  batch p50= 7592.1us  p99=  7649.2us
  rvisor Ring fetch   (mem, durable=false)                       2232723 msgs/s (  136.3 MiB/s)  batch p50=   27.1us  p99=    44.1us
  nats JS Memory pull (ack_policy=none)                           457972 msgs/s (   28.0 MiB/s)  batch p50=  128.0us  p99=   498.2us
  rvisor Ring fetch   (WAL buffered)                             2537617 msgs/s (  154.9 MiB/s)  batch p50=   23.6us  p99=    38.0us
  nats JS File pull   (default sync=2m)                           388863 msgs/s (   23.7 MiB/s)  batch p50=  152.0us  p99=   204.1us
  rvisor Ring fetch   (WAL fdatasync)                            2236030 msgs/s (  136.5 MiB/s)  batch p50=   26.5us  p99=    37.4us
  nats JS File pull   (sync_interval=always)                      302457 msgs/s (   18.5 MiB/s)  batch p50=  209.5us  p99=   222.1us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5503550 msgs/s (  335.9 MiB/s)  batch p50=   36.8us  p99=    68.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                1578735 msgs/s (   96.4 MiB/s)  batch p50=  156.3us  p99=   214.5us
  nats JS Memory pub  (bounded stream, pipelined)                 479297 msgs/s (   29.3 MiB/s)  batch p50=  446.5us  p99=  1420.8us
  rvisor Ring append  (WAL buffered, durable=true)               3839979 msgs/s (  234.4 MiB/s)  batch p50=   56.3us  p99=   160.6us
  nats JS File pub    (default sync=2m, buffered)                 356431 msgs/s (   21.8 MiB/s)  batch p50=  673.8us  p99=  1253.9us
  rvisor Ring append  (WAL fdatasync, durable=true)              1010516 msgs/s (   61.7 MiB/s)  batch p50=  247.9us  p99=   280.0us
  nats JS File pub    (sync_interval=always fsync)                  8425 msgs/s (    0.5 MiB/s)  batch p50=29950.0us  p99= 29950.0us
  rvisor Ring fetch   (mem, durable=false)                       6224115 msgs/s (  379.9 MiB/s)  batch p50=   36.6us  p99=    52.0us
  nats JS Memory pull (ack_policy=none)                           616106 msgs/s (   37.6 MiB/s)  batch p50=  355.4us  p99=  1902.8us
  rvisor Ring fetch   (WAL buffered)                             6059438 msgs/s (  369.8 MiB/s)  batch p50=   37.3us  p99=    59.7us
  nats JS File pull   (default sync=2m)                           536495 msgs/s (   32.7 MiB/s)  batch p50=  428.9us  p99=   792.7us
  rvisor Ring fetch   (WAL fdatasync)                            5864922 msgs/s (  358.0 MiB/s)  batch p50=   37.7us  p99=    58.3us
  nats JS File pull   (sync_interval=always)                      268127 msgs/s (   16.4 MiB/s)  batch p50=  418.4us  p99=   418.4us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       7154807 msgs/s (  436.7 MiB/s)  batch p50=   90.7us  p99=   495.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1885951 msgs/s (  115.1 MiB/s)  batch p50=  520.8us  p99=   578.6us
  nats JS Memory pub  (bounded stream, pipelined)                 547517 msgs/s (   33.4 MiB/s)  batch p50= 1557.3us  p99=  2574.7us
  rvisor Ring append  (WAL buffered, durable=true)               7102923 msgs/s (  433.5 MiB/s)  batch p50=  128.9us  p99=   167.4us
  nats JS File pub    (default sync=2m, buffered)                 418096 msgs/s (   25.5 MiB/s)  batch p50= 2342.9us  p99=  3046.5us
  rvisor Ring append  (WAL fdatasync, durable=true)              2612502 msgs/s (  159.5 MiB/s)  batch p50=  371.8us  p99=   577.7us
  nats JS File pub    (sync_interval=always fsync)                  8625 msgs/s (    0.5 MiB/s)  batch p50=118726.9us  p99=118726.9us
  rvisor Ring fetch   (mem, durable=false)                       9786839 msgs/s (  597.3 MiB/s)  batch p50=   81.1us  p99=    87.6us
  nats JS Memory pull (ack_policy=none)                           769868 msgs/s (   47.0 MiB/s)  batch p50= 1167.5us  p99=  2118.7us
  rvisor Ring fetch   (WAL buffered)                            10059446 msgs/s (  614.0 MiB/s)  batch p50=   83.7us  p99=   108.5us
  nats JS File pull   (default sync=2m)                           635560 msgs/s (   38.8 MiB/s)  batch p50= 1397.4us  p99=  2070.7us
  rvisor Ring fetch   (WAL fdatasync)                           10149775 msgs/s (  619.5 MiB/s)  batch p50=   82.8us  p99=   100.5us
  nats JS File pull   (sync_interval=always)                      592529 msgs/s (   36.2 MiB/s)  batch p50= 1727.9us  p99=  1727.9us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1649914 msgs/s (  402.8 MiB/s)  batch p50=   35.6us  p99=    64.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 846489 msgs/s (  206.7 MiB/s)  batch p50=   74.0us  p99=   108.1us
  nats JS Memory pub  (bounded stream, pipelined)                 323319 msgs/s (   78.9 MiB/s)  batch p50=  168.5us  p99=   714.1us
  rvisor Ring append  (WAL buffered, durable=true)               1353812 msgs/s (  330.5 MiB/s)  batch p50=   43.8us  p99=    75.7us
  nats JS File pub    (default sync=2m, buffered)                 273402 msgs/s (   66.7 MiB/s)  batch p50=  218.8us  p99=   672.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               294142 msgs/s (   71.8 MiB/s)  batch p50=  214.0us  p99=   236.5us
  nats JS File pub    (sync_interval=always fsync)                  8236 msgs/s (    2.0 MiB/s)  batch p50= 7777.2us  p99=  7810.0us
  rvisor Ring fetch   (mem, durable=false)                       2065510 msgs/s (  504.3 MiB/s)  batch p50=   28.7us  p99=    47.1us
  nats JS Memory pull (ack_policy=none)                           356865 msgs/s (   87.1 MiB/s)  batch p50=  166.7us  p99=   503.9us
  rvisor Ring fetch   (WAL buffered)                             2207225 msgs/s (  538.9 MiB/s)  batch p50=   27.1us  p99=    44.7us
  nats JS File pull   (default sync=2m)                           317327 msgs/s (   77.5 MiB/s)  batch p50=  180.2us  p99=   222.1us
  rvisor Ring fetch   (WAL fdatasync)                            2042455 msgs/s (  498.6 MiB/s)  batch p50=   28.4us  p99=    39.1us
  nats JS File pull   (sync_interval=always)                      275705 msgs/s (   67.3 MiB/s)  batch p50=  178.9us  p99=   226.0us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3019347 msgs/s (  737.1 MiB/s)  batch p50=   76.6us  p99=   277.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                1209240 msgs/s (  295.2 MiB/s)  batch p50=  205.4us  p99=   356.2us
  nats JS Memory pub  (bounded stream, pipelined)                 401422 msgs/s (   98.0 MiB/s)  batch p50=  521.7us  p99=  1707.6us
  rvisor Ring append  (WAL buffered, durable=true)               1839712 msgs/s (  449.1 MiB/s)  batch p50=  128.8us  p99=   320.7us
  nats JS File pub    (default sync=2m, buffered)                 323292 msgs/s (   78.9 MiB/s)  batch p50=  734.4us  p99=  1514.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               803048 msgs/s (  196.1 MiB/s)  batch p50=  307.2us  p99=   358.3us
  nats JS File pub    (sync_interval=always fsync)                  8400 msgs/s (    2.1 MiB/s)  batch p50=30325.5us  p99= 30325.5us
  rvisor Ring fetch   (mem, durable=false)                       4180746 msgs/s ( 1020.7 MiB/s)  batch p50=   53.0us  p99=    82.9us
  nats JS Memory pull (ack_policy=none)                           537047 msgs/s (  131.1 MiB/s)  batch p50=  419.6us  p99=  1263.1us
  rvisor Ring fetch   (WAL buffered)                             4356717 msgs/s ( 1063.7 MiB/s)  batch p50=   50.7us  p99=    80.5us
  nats JS File pull   (default sync=2m)                           473666 msgs/s (  115.6 MiB/s)  batch p50=  460.2us  p99=   840.3us
  rvisor Ring fetch   (WAL fdatasync)                            4417940 msgs/s ( 1078.6 MiB/s)  batch p50=   50.0us  p99=    72.0us
  nats JS File pull   (sync_interval=always)                      408281 msgs/s (   99.7 MiB/s)  batch p50=  500.2us  p99=   500.2us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4414449 msgs/s ( 1077.7 MiB/s)  batch p50=  202.6us  p99=   536.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1585616 msgs/s (  387.1 MiB/s)  batch p50=  619.5us  p99=   693.7us
  nats JS Memory pub  (bounded stream, pipelined)                 500487 msgs/s (  122.2 MiB/s)  batch p50= 1565.7us  p99=  3125.4us
  rvisor Ring append  (WAL buffered, durable=true)               2644739 msgs/s (  645.7 MiB/s)  batch p50=  332.5us  p99=   574.8us
  nats JS File pub    (default sync=2m, buffered)                 367305 msgs/s (   89.7 MiB/s)  batch p50= 2740.0us  p99=  3376.6us
  rvisor Ring append  (WAL fdatasync, durable=true)              1423266 msgs/s (  347.5 MiB/s)  batch p50=  694.6us  p99=  1059.1us
  nats JS File pub    (sync_interval=always fsync)                  8524 msgs/s (    2.1 MiB/s)  batch p50=120124.8us  p99=120124.8us
  rvisor Ring fetch   (mem, durable=false)                       6325112 msgs/s ( 1544.2 MiB/s)  batch p50=  120.6us  p99=   148.6us
  nats JS Memory pull (ack_policy=none)                           745387 msgs/s (  182.0 MiB/s)  batch p50= 1277.6us  p99=  2033.2us
  rvisor Ring fetch   (WAL buffered)                             6290301 msgs/s ( 1535.7 MiB/s)  batch p50=  125.2us  p99=   148.2us
  nats JS File pull   (default sync=2m)                           539413 msgs/s (  131.7 MiB/s)  batch p50= 1560.2us  p99=  2336.9us
  rvisor Ring fetch   (WAL fdatasync)                            6780320 msgs/s ( 1655.4 MiB/s)  batch p50=  116.6us  p99=   148.0us
  nats JS File pull   (sync_interval=always)                      377562 msgs/s (   92.2 MiB/s)  batch p50= 2712.0us  p99=  2712.0us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        964117 msgs/s (  941.5 MiB/s)  batch p50=   63.6us  p99=   104.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 708185 msgs/s (  691.6 MiB/s)  batch p50=   89.2us  p99=   120.5us
  nats JS Memory pub  (bounded stream, pipelined)                 248299 msgs/s (  242.5 MiB/s)  batch p50=  226.6us  p99=   680.9us
  rvisor Ring append  (WAL buffered, durable=true)                519720 msgs/s (  507.5 MiB/s)  batch p50=  118.0us  p99=   174.4us
  nats JS File pub    (default sync=2m, buffered)                 202637 msgs/s (  197.9 MiB/s)  batch p50=  286.3us  p99=   819.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               199556 msgs/s (  194.9 MiB/s)  batch p50=  315.5us  p99=   341.4us
  nats JS File pub    (sync_interval=always fsync)                  8011 msgs/s (    7.8 MiB/s)  batch p50= 7930.9us  p99=  8017.2us
  rvisor Ring fetch   (mem, durable=false)                       1367575 msgs/s ( 1335.5 MiB/s)  batch p50=   43.9us  p99=    68.2us
  nats JS Memory pull (ack_policy=none)                           295316 msgs/s (  288.4 MiB/s)  batch p50=  207.2us  p99=   288.8us
  rvisor Ring fetch   (WAL buffered)                             1328247 msgs/s ( 1297.1 MiB/s)  batch p50=   45.0us  p99=    69.0us
  nats JS File pull   (default sync=2m)                           251065 msgs/s (  245.2 MiB/s)  batch p50=  210.3us  p99=   603.6us
  rvisor Ring fetch   (WAL fdatasync)                            1281635 msgs/s ( 1251.6 MiB/s)  batch p50=   43.4us  p99=    70.2us
  nats JS File pull   (sync_interval=always)                      173193 msgs/s (  169.1 MiB/s)  batch p50=  227.2us  p99=   234.2us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1523670 msgs/s ( 1488.0 MiB/s)  batch p50=  156.9us  p99=   355.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1061451 msgs/s ( 1036.6 MiB/s)  batch p50=  238.6us  p99=   280.4us
  nats JS Memory pub  (bounded stream, pipelined)                 330379 msgs/s (  322.6 MiB/s)  batch p50=  691.6us  p99=  1403.5us
  rvisor Ring append  (WAL buffered, durable=true)                725325 msgs/s (  708.3 MiB/s)  batch p50=  339.3us  p99=   525.3us
  nats JS File pub    (default sync=2m, buffered)                 266240 msgs/s (  260.0 MiB/s)  batch p50=  872.2us  p99=  1613.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               382938 msgs/s (  374.0 MiB/s)  batch p50=  670.3us  p99=   747.9us
  nats JS File pub    (sync_interval=always fsync)                  7615 msgs/s (    7.4 MiB/s)  batch p50=33552.5us  p99= 33552.5us
  rvisor Ring fetch   (mem, durable=false)                       2368141 msgs/s ( 2312.6 MiB/s)  batch p50=   95.9us  p99=   129.0us
  nats JS Memory pull (ack_policy=none)                           455367 msgs/s (  444.7 MiB/s)  batch p50=  519.4us  p99=  1278.0us
  rvisor Ring fetch   (WAL buffered)                             2333601 msgs/s ( 2278.9 MiB/s)  batch p50=   97.3us  p99=   124.9us
  nats JS File pull   (default sync=2m)                           368606 msgs/s (  360.0 MiB/s)  batch p50=  523.4us  p99=  2679.8us
  rvisor Ring fetch   (WAL fdatasync)                            1826235 msgs/s ( 1783.4 MiB/s)  batch p50=  122.7us  p99=   174.2us
  nats JS File pull   (sync_interval=always)                      196877 msgs/s (  192.3 MiB/s)  batch p50=  556.2us  p99=   556.2us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1504978 msgs/s ( 1469.7 MiB/s)  batch p50=  642.2us  p99=   840.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1277138 msgs/s ( 1247.2 MiB/s)  batch p50=  782.8us  p99=   847.4us
  nats JS Memory pub  (bounded stream, pipelined)                 391000 msgs/s (  381.8 MiB/s)  batch p50= 2259.8us  p99=  3768.1us
  rvisor Ring append  (WAL buffered, durable=true)                745240 msgs/s (  727.8 MiB/s)  batch p50= 1336.9us  p99=  1498.8us
  nats JS File pub    (default sync=2m, buffered)                 299092 msgs/s (  292.1 MiB/s)  batch p50= 3531.7us  p99=  3950.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               489745 msgs/s (  478.3 MiB/s)  batch p50= 2056.1us  p99=  2405.2us
  nats JS File pub    (sync_interval=always fsync)                  7701 msgs/s (    7.5 MiB/s)  batch p50=132972.0us  p99=132972.0us
  rvisor Ring fetch   (mem, durable=false)                       2215673 msgs/s ( 2163.7 MiB/s)  batch p50=  371.1us  p99=   479.8us
  nats JS Memory pull (ack_policy=none)                           584584 msgs/s (  570.9 MiB/s)  batch p50= 1606.5us  p99=  2585.1us
  rvisor Ring fetch   (WAL buffered)                             2146283 msgs/s ( 2096.0 MiB/s)  batch p50=  356.3us  p99=   490.5us
  nats JS File pull   (default sync=2m)                           422205 msgs/s (  412.3 MiB/s)  batch p50= 1750.1us  p99=  4066.7us
  rvisor Ring fetch   (WAL fdatasync)                            1959559 msgs/s ( 1913.6 MiB/s)  batch p50=  459.2us  p99=   601.0us
  nats JS File pull   (sync_interval=always)                      338003 msgs/s (  330.1 MiB/s)  batch p50= 3029.4us  p99=  3029.4us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        407307 msgs/s ( 1591.0 MiB/s)  batch p50=  151.2us  p99=   209.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 404254 msgs/s ( 1579.1 MiB/s)  batch p50=  153.5us  p99=   216.0us
  nats JS Memory pub  (bounded stream, pipelined)                 140736 msgs/s (  549.8 MiB/s)  batch p50=  398.7us  p99=  1085.3us
  rvisor Ring append  (WAL buffered, durable=true)                189867 msgs/s (  741.7 MiB/s)  batch p50=  327.8us  p99=   405.4us
  nats JS File pub    (default sync=2m, buffered)                 121213 msgs/s (  473.5 MiB/s)  batch p50=  444.7us  p99=  1151.1us
  rvisor Ring append  (WAL fdatasync, durable=true)                99034 msgs/s (  386.9 MiB/s)  batch p50=  646.0us  p99=   670.5us
  nats JS File pub    (sync_interval=always fsync)                  6704 msgs/s (   26.2 MiB/s)  batch p50= 9520.7us  p99=  9527.8us
  rvisor Ring fetch   (mem, durable=false)                        697594 msgs/s ( 2725.0 MiB/s)  batch p50=   84.1us  p99=   126.0us
  nats JS Memory pull (ack_policy=none)                           193494 msgs/s (  755.8 MiB/s)  batch p50=  334.3us  p99=   486.6us
  rvisor Ring fetch   (WAL buffered)                              710024 msgs/s ( 2773.5 MiB/s)  batch p50=   84.3us  p99=   114.8us
  nats JS File pull   (default sync=2m)                           160213 msgs/s (  625.8 MiB/s)  batch p50=  284.0us  p99=  1746.2us
  rvisor Ring fetch   (WAL fdatasync)                             667054 msgs/s ( 2605.7 MiB/s)  batch p50=   85.8us  p99=   116.2us
  nats JS File pull   (sync_interval=always)                      110044 msgs/s (  429.9 MiB/s)  batch p50=  337.2us  p99=   678.2us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        421195 msgs/s ( 1645.3 MiB/s)  batch p50=  585.8us  p99=   739.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 544940 msgs/s ( 2128.7 MiB/s)  batch p50=  467.0us  p99=   559.9us
  nats JS Memory pub  (bounded stream, pipelined)                 192098 msgs/s (  750.4 MiB/s)  batch p50= 1190.0us  p99=  2254.6us
  rvisor Ring append  (WAL buffered, durable=true)                190726 msgs/s (  745.0 MiB/s)  batch p50= 1331.8us  p99=  1404.8us
  nats JS File pub    (default sync=2m, buffered)                 157708 msgs/s (  616.0 MiB/s)  batch p50= 1466.1us  p99=  2263.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               126633 msgs/s (  494.7 MiB/s)  batch p50= 1994.4us  p99=  2162.5us
  nats JS File pub    (sync_interval=always fsync)                  5842 msgs/s (   22.8 MiB/s)  batch p50=43667.7us  p99= 43667.7us
  rvisor Ring fetch   (mem, durable=false)                        519611 msgs/s ( 2029.7 MiB/s)  batch p50=  450.3us  p99=   597.2us
  nats JS Memory pull (ack_policy=none)                           247750 msgs/s (  967.8 MiB/s)  batch p50= 1082.7us  p99=  1249.8us
  rvisor Ring fetch   (WAL buffered)                              538680 msgs/s ( 2104.2 MiB/s)  batch p50=  426.9us  p99=   550.6us
  nats JS File pull   (default sync=2m)                           202395 msgs/s (  790.6 MiB/s)  batch p50=  837.7us  p99=  2534.5us
  rvisor Ring fetch   (WAL fdatasync)                             641581 msgs/s ( 2506.2 MiB/s)  batch p50=  346.3us  p99=   486.1us
  nats JS File pull   (sync_interval=always)                      129051 msgs/s (  504.1 MiB/s)  batch p50= 1611.9us  p99=  1611.9us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        417901 msgs/s ( 1632.4 MiB/s)  batch p50= 2433.7us  p99=  2486.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 527095 msgs/s ( 2059.0 MiB/s)  batch p50= 1746.0us  p99=  2240.8us
  nats JS Memory pub  (bounded stream, pipelined)                 193600 msgs/s (  756.2 MiB/s)  batch p50= 5105.0us  p99=  6071.7us
  rvisor Ring append  (WAL buffered, durable=true)                184662 msgs/s (  721.3 MiB/s)  batch p50= 5523.4us  p99=  5637.9us
  nats JS File pub    (default sync=2m, buffered)                 186659 msgs/s (  729.1 MiB/s)  batch p50= 5289.1us  p99=  6003.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               129429 msgs/s (  505.6 MiB/s)  batch p50= 7905.7us  p99=  8017.0us
  nats JS File pub    (sync_interval=always fsync)                  6428 msgs/s (   25.1 MiB/s)  batch p50=159292.3us  p99=159292.3us
  rvisor Ring fetch   (mem, durable=false)                        537107 msgs/s ( 2098.1 MiB/s)  batch p50= 1339.7us  p99=  1692.2us
  nats JS Memory pull (ack_policy=none)                           289739 msgs/s ( 1131.8 MiB/s)  batch p50= 3639.6us  p99=  4122.9us
  rvisor Ring fetch   (WAL buffered)                              456255 msgs/s ( 1782.2 MiB/s)  batch p50= 1556.5us  p99=  1983.4us
  nats JS File pull   (default sync=2m)                           229499 msgs/s (  896.5 MiB/s)  batch p50= 3791.1us  p99=  4770.9us
  rvisor Ring fetch   (WAL fdatasync)                             659330 msgs/s ( 2575.5 MiB/s)  batch p50= 1372.5us  p99=  1809.0us
  nats JS File pull   (sync_interval=always)                      130803 msgs/s (  510.9 MiB/s)  batch p50= 7828.2us  p99=  7828.2us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                13165711 msgs/s (  803.6 MiB/s)  wave p50=  572.2us  p99=  1214.9us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2384327 msgs/s ( 2328.4 MiB/s)  wave p50=  592.7us  p99=  1446.7us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   952939 msgs/s | put=  2636907 (p50=  23.1us) | consume=  1492198 (p50=  25.9us, p99=   41.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   682305 msgs/s | put=  2630021 (p50=  23.3us) | consume=   921323 (p50=  52.3us, p99=   77.9us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   215453 msgs/s | put=   388124 (p50= 150.6us) | consume=   484287 (p50= 123.4us, p99=  331.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   120084 msgs/s | put=   346999 (p50= 150.8us) | consume=   183632 (p50= 322.3us, p99= 1198.6us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   856095 msgs/s | put=  2606123 (p50=  23.1us) | consume=  1274888 (p50= 142.1us, p99= 3581.5us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   113092 msgs/s | put=   334522 (p50= 164.0us) | consume=   170852 (p50=1404.0us, p99= 3129.7us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2089595 msgs/s | put=  7374135 (p50=  32.5us) | consume=  2915856 (p50=  42.4us, p99=   62.1us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1480456 msgs/s | put=  7779681 (p50=  31.2us) | consume=  1828396 (p50=  91.7us, p99=  126.7us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   267526 msgs/s | put=   440619 (p50= 474.8us) | consume=   681002 (p50= 356.1us, p99=  428.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   148429 msgs/s | put=   415101 (p50= 507.9us) | consume=   231044 (p50= 988.9us, p99= 2065.8us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1595322 msgs/s | put=  7133720 (p50=  33.6us) | consume=  2054850 (p50= 323.8us, p99= 2941.9us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   115647 msgs/s | put=   393256 (p50= 534.6us) | consume=   163823 (p50=6024.8us, p99= 9724.1us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   499694 msgs/s | put=  1429964 (p50=  43.0us) | consume=   768104 (p50=  47.7us, p99=   70.4us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   411939 msgs/s | put=  1439585 (p50=  42.5us) | consume=   577068 (p50=  74.4us, p99=  104.2us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   123911 msgs/s | put=   222954 (p50= 249.3us) | consume=   278933 (p50= 211.4us, p99=  317.8us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    95560 msgs/s | put=   242010 (p50= 224.2us) | consume=   157914 (p50= 378.6us, p99= 1013.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   514713 msgs/s | put=  1428889 (p50=  42.9us) | consume=   804515 (p50= 174.2us, p99= 4420.5us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    92436 msgs/s | put=   205581 (p50= 275.2us) | consume=   167952 (p50=1388.5us, p99= 2745.9us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   983504 msgs/s | put=  3056408 (p50=  78.5us) | consume=  1450135 (p50= 110.5us, p99=  135.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   809032 msgs/s | put=  3553783 (p50=  68.7us) | consume=  1047500 (p50= 148.8us, p99=  242.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   178969 msgs/s | put=   280714 (p50= 758.5us) | consume=   493776 (p50= 499.3us, p99=  598.9us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   123450 msgs/s | put=   308968 (p50= 666.4us) | consume=   205597 (p50=1133.7us, p99= 1829.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   904115 msgs/s | put=  3120957 (p50=  78.6us) | consume=  1272849 (p50= 451.1us, p99= 2903.9us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   104604 msgs/s | put=   291980 (p50= 723.9us) | consume=   163001 (p50=5896.6us, p99= 8690.5us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 17.11s
```

#### Trial, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/b1531414b1d74cb8/out/comparator_bench-b1531414b1d74cb8)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              47765 ops/s     op p50=   20.3us  p99=    36.7us
  valkey SET      (64B, 1c, P=1, mem)                              37419 ops/s     op p50=   26.0us  p99=    43.7us
  rvisor DictGet  (64B, 1c, P=1, mem)                              48387 ops/s     op p50=   20.1us  p99=    35.6us
  valkey GET      (64B, 1c, P=1, mem)                              45298 ops/s     op p50=   21.4us  p99=    38.7us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1368382 ops/s     wave p50=   45.5us  p99=    67.7us
  valkey SET      (64B, 1c, P=64, mem)                           1014622 ops/s     wave p50=   61.8us  p99=    81.7us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1685561 ops/s     wave p50=   36.6us  p99=    59.0us
  valkey GET      (64B, 1c, P=64, mem)                           1248156 ops/s     wave p50=   49.8us  p99=    74.4us
  rvisor DictPut  (64B, 16c, P=1, mem)                            214541 ops/s     op p50=   63.8us  p99=   150.4us
  valkey SET      (64B, 16c, P=1, mem)                            113634 ops/s     op p50=  135.5us  p99=   246.9us
  rvisor DictGet  (64B, 16c, P=1, mem)                            218699 ops/s     op p50=   55.2us  p99=   168.9us
  valkey GET      (64B, 16c, P=1, mem)                            116642 ops/s     op p50=  132.7us  p99=   240.1us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1624995 ops/s     wave p50=  135.5us  p99=   363.2us
  valkey SET      (64B, 16c, P=16, mem)                           957096 ops/s     wave p50=  246.2us  p99=   470.7us
  rvisor DictGet  (64B, 16c, P=16, mem)                          1996560 ops/s     wave p50=   92.2us  p99=   250.3us
  valkey GET      (64B, 16c, P=16, mem)                          1077804 ops/s     wave p50=  221.7us  p99=   415.7us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            43451 ops/s     op p50=   23.6us  p99=    38.6us
  valkey SET      (1024B, 1c, P=1, mem)                            41898 ops/s     op p50=   22.7us  p99=    43.1us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            44145 ops/s     op p50=   21.8us  p99=    40.2us
  valkey GET      (1024B, 1c, P=1, mem)                            43314 ops/s     op p50=   22.0us  p99=    40.9us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1009439 ops/s     wave p50=   61.4us  p99=    88.2us
  valkey SET      (1024B, 1c, P=64, mem)                          701449 ops/s     wave p50=   88.9us  p99=   113.9us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1243711 ops/s     wave p50=   49.8us  p99=    73.3us
  valkey GET      (1024B, 1c, P=64, mem)                          949910 ops/s     wave p50=   65.4us  p99=    96.4us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          191634 ops/s     op p50=   65.7us  p99=   158.5us
  valkey SET      (1024B, 16c, P=1, mem)                          110651 ops/s     op p50=  139.0us  p99=   253.9us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          189035 ops/s     op p50=   63.4us  p99=   170.8us
  valkey GET      (1024B, 16c, P=1, mem)                          111948 ops/s     op p50=  138.3us  p99=   250.7us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1381906 ops/s     wave p50=  163.7us  p99=   419.0us
  valkey SET      (1024B, 16c, P=16, mem)                         828168 ops/s     wave p50=  281.9us  p99=   532.9us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2027492 ops/s     wave p50=  108.1us  p99=   242.1us
  valkey GET      (1024B, 16c, P=16, mem)                         826596 ops/s     wave p50=  290.5us  p99=   549.3us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1778114 keys/s    batch p50=   35.2us  p99=    55.4us
  valkey MSET     (64B, 1c, B=64, mem)                           1538282 keys/s    batch p50=   40.6us  p99=    62.5us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2167165 keys/s    batch p50=   28.5us  p99=    46.4us
  valkey MGET     (64B, 1c, B=64, mem)                           1867562 keys/s    batch p50=   33.0us  p99=    55.9us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2867957 keys/s    batch p50=  359.5us  p99=  1350.0us
  valkey MSET     (64B, 16c, B=64, mem)                          3020057 keys/s    batch p50=  309.6us  p99=   576.4us
  rvisor DictGet  (64B, 16c, B=64, mem)                          7278347 keys/s    batch p50=  108.1us  p99=   261.9us
  valkey MGET     (64B, 16c, B=64, mem)                          3776961 keys/s    batch p50=  252.5us  p99=   416.9us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1156175 keys/s    batch p50=   53.6us  p99=    79.4us
  valkey MSET     (1024B, 1c, B=64, mem)                         1159616 keys/s    batch p50=   53.9us  p99=    74.8us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1354606 keys/s    batch p50=   45.9us  p99=    69.8us
  valkey MGET     (1024B, 1c, B=64, mem)                         1313183 keys/s    batch p50=   47.4us  p99=    72.8us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2072312 keys/s    batch p50=  444.8us  p99=  1868.1us
  valkey MSET     (1024B, 16c, B=64, mem)                        1559533 keys/s    batch p50=  654.2us  p99=   812.3us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3221384 keys/s    batch p50=  186.6us  p99=   784.1us
  valkey MGET     (1024B, 16c, B=64, mem)                        1879641 keys/s    batch p50=  529.2us  p99=   772.1us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    43905 ops/s     op p50=   23.5us  p99=    38.1us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     43626 ops/s     op p50=   21.6us  p99=    40.9us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     6460 ops/s     op p50=  150.9us  p99=   193.2us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    41820 ops/s     op p50=   21.9us  p99=    42.4us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                6985 ops/s     op p50=  139.1us  p99=   187.8us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  218387 ops/s     op p50=   64.7us  p99=   148.4us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   150531 ops/s     op p50=   95.6us  p99=   285.2us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   52161 ops/s     op p50=  294.4us  p99=   538.3us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  114316 ops/s     op p50=  135.1us  p99=   247.3us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              50055 ops/s     op p50=  295.7us  p99=   513.3us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1290056 keys/s    batch p50=  786.4us  p99=  1007.9us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1401061 keys/s    batch p50=  643.8us  p99=  1203.3us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 49221 ops/s     op p50=   19.6us  p99=    36.9us
  valkey INCRBY     (1c, P=1, mem)                                 38267 ops/s     op p50=   25.5us  p99=    42.1us
  rvisor CounterAdd (1c, P=64, mem)                              2062664 ops/s     wave p50=   30.1us  p99=    48.6us
  valkey INCRBY     (1c, P=64, mem)                              1136469 ops/s     wave p50=   55.1us  p99=    77.6us
  rvisor CounterAdd (16c, P=1, mem)                               214464 ops/s     op p50=   57.3us  p99=   157.6us
  valkey INCRBY     (16c, P=1, mem)                               117597 ops/s     op p50=  131.3us  p99=   241.0us
  rvisor CounterAdd (16c, P=16, mem)                             2146933 ops/s     wave p50=   76.5us  p99=   249.7us
  valkey INCRBY     (16c, P=16, mem)                             1096997 ops/s     wave p50=  217.2us  p99=   408.7us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        6524 ops/s     op p50=  149.8us  p99=   181.4us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   7131 ops/s     op p50=  138.0us  p99=   164.4us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      62003 ops/s     op p50=  247.0us  p99=   340.9us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 53818 ops/s     op p50=  268.9us  p99=   512.4us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    630218 ops/s     wave p50=  359.2us  p99=   479.8us
  valkey INCRBY     (16c, P=16, appendfsync=always)               450745 ops/s     wave p50=  525.3us  p99=   769.6us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             48193 ops/s     op p50=   19.9us  p99=    36.7us
  valkey Lua EVAL bound (1c, P=1, mem)                             36122 ops/s     op p50=   26.6us  p99=    49.1us
  rvisor BoundedCounter (16c, P=1, mem)                           201112 ops/s     op p50=   56.8us  p99=   161.6us
  valkey Lua EVAL bound (16c, P=1, mem)                            78027 ops/s     op p50=  192.8us  p99=   365.9us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   14989 cycles/s  cycle p50=   63.3us  p99=    90.3us
  rvisor Lock (1c, WAL buffered)                                   15540 cycles/s  cycle p50=   62.4us  p99=    89.3us
  rvisor Lock (1c, WAL fdatasync)                                   2973 cycles/s  cycle p50=  330.8us  p99=   370.0us
  valkey Lock (1c, appendonly=no)                                  13934 cycles/s  cycle p50=   69.4us  p99=    98.1us
  valkey Lock (1c, appendfsync=always)                              3056 cycles/s  cycle p50=  324.4us  p99=   395.8us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  71553 cycles/s  cycle p50=  212.5us  p99=   366.4us
  rvisor Lock (16c, WAL buffered)                                  65983 cycles/s  cycle p50=  231.7us  p99=   392.1us
  rvisor Lock (16c, WAL fdatasync)                                 25014 cycles/s  cycle p50=  627.3us  p99=   754.2us
  valkey Lock (16c, appendonly=no)                                 33956 cycles/s  cycle p50=  460.8us  p99=   630.5us
  valkey Lock (16c, appendfsync=always)                            16861 cycles/s  cycle p50=  886.4us  p99=  1343.2us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2257318 msgs/s (  137.8 MiB/s)  batch p50=   27.3us  p99=    48.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 876677 msgs/s (   53.5 MiB/s)  batch p50=   71.0us  p99=   101.7us
  nats JS Memory pub  (bounded stream, pipelined)                 372405 msgs/s (   22.7 MiB/s)  batch p50=  148.0us  p99=   681.2us
  rvisor Ring append  (WAL buffered, durable=true)               1924459 msgs/s (  117.5 MiB/s)  batch p50=   31.5us  p99=    56.6us
  nats JS File pub    (default sync=2m, buffered)                 303088 msgs/s (   18.5 MiB/s)  batch p50=  201.3us  p99=   534.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               315966 msgs/s (   19.3 MiB/s)  batch p50=  197.1us  p99=   221.5us
  nats JS File pub    (sync_interval=always fsync)                  8525 msgs/s (    0.5 MiB/s)  batch p50= 7427.3us  p99=  7540.7us
  rvisor Ring fetch   (mem, durable=false)                       2489245 msgs/s (  151.9 MiB/s)  batch p50=   23.9us  p99=    42.6us
  nats JS Memory pull (ack_policy=none)                           461579 msgs/s (   28.2 MiB/s)  batch p50=  127.8us  p99=   388.7us
  rvisor Ring fetch   (WAL buffered)                             2306610 msgs/s (  140.8 MiB/s)  batch p50=   26.6us  p99=    44.9us
  nats JS File pull   (default sync=2m)                           397684 msgs/s (   24.3 MiB/s)  batch p50=  150.3us  p99=   211.4us
  rvisor Ring fetch   (WAL fdatasync)                            2494646 msgs/s (  152.3 MiB/s)  batch p50=   23.8us  p99=    32.9us
  nats JS File pull   (sync_interval=always)                      310959 msgs/s (   19.0 MiB/s)  batch p50=  182.9us  p99=   207.8us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5694978 msgs/s (  347.6 MiB/s)  batch p50=   36.2us  p99=    91.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1672088 msgs/s (  102.1 MiB/s)  batch p50=  148.4us  p99=   183.6us
  nats JS Memory pub  (bounded stream, pipelined)                 479769 msgs/s (   29.3 MiB/s)  batch p50=  464.6us  p99=  1316.4us
  rvisor Ring append  (WAL buffered, durable=true)               4234141 msgs/s (  258.4 MiB/s)  batch p50=   51.7us  p99=   150.0us
  nats JS File pub    (default sync=2m, buffered)                 381436 msgs/s (   23.3 MiB/s)  batch p50=  612.6us  p99=  1209.3us
  rvisor Ring append  (WAL fdatasync, durable=true)              1088760 msgs/s (   66.5 MiB/s)  batch p50=  227.6us  p99=   266.0us
  nats JS File pub    (sync_interval=always fsync)                  8468 msgs/s (    0.5 MiB/s)  batch p50=29998.8us  p99= 29998.8us
  rvisor Ring fetch   (mem, durable=false)                       6540190 msgs/s (  399.2 MiB/s)  batch p50=   34.6us  p99=    53.8us
  nats JS Memory pull (ack_policy=none)                           635624 msgs/s (   38.8 MiB/s)  batch p50=  356.4us  p99=  1249.0us
  rvisor Ring fetch   (WAL buffered)                             6587240 msgs/s (  402.1 MiB/s)  batch p50=   35.0us  p99=    49.8us
  nats JS File pull   (default sync=2m)                           579355 msgs/s (   35.4 MiB/s)  batch p50=  389.9us  p99=   815.6us
  rvisor Ring fetch   (WAL fdatasync)                            6369352 msgs/s (  388.8 MiB/s)  batch p50=   35.0us  p99=    55.0us
  nats JS File pull   (sync_interval=always)                      467983 msgs/s (   28.6 MiB/s)  batch p50=  472.7us  p99=   472.7us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       7037396 msgs/s (  429.5 MiB/s)  batch p50=   97.0us  p99=   474.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                1945642 msgs/s (  118.8 MiB/s)  batch p50=  508.7us  p99=   608.5us
  nats JS Memory pub  (bounded stream, pipelined)                 554211 msgs/s (   33.8 MiB/s)  batch p50= 1429.5us  p99=  3034.1us
  rvisor Ring append  (WAL buffered, durable=true)               7199426 msgs/s (  439.4 MiB/s)  batch p50=  129.4us  p99=   157.8us
  nats JS File pub    (default sync=2m, buffered)                 396363 msgs/s (   24.2 MiB/s)  batch p50= 2466.4us  p99=  2920.2us
  rvisor Ring append  (WAL fdatasync, durable=true)              2610114 msgs/s (  159.3 MiB/s)  batch p50=  368.3us  p99=   572.8us
  nats JS File pub    (sync_interval=always fsync)                  8575 msgs/s (    0.5 MiB/s)  batch p50=119418.6us  p99=119418.6us
  rvisor Ring fetch   (mem, durable=false)                       9541236 msgs/s (  582.4 MiB/s)  batch p50=   85.4us  p99=   108.7us
  nats JS Memory pull (ack_policy=none)                           830099 msgs/s (   50.7 MiB/s)  batch p50= 1133.8us  p99=  1854.9us
  rvisor Ring fetch   (WAL buffered)                            10081531 msgs/s (  615.3 MiB/s)  batch p50=   82.7us  p99=   112.2us
  nats JS File pull   (default sync=2m)                           637446 msgs/s (   38.9 MiB/s)  batch p50= 1389.7us  p99=  1927.4us
  rvisor Ring fetch   (WAL fdatasync)                            9990969 msgs/s (  609.8 MiB/s)  batch p50=   84.2us  p99=   108.8us
  nats JS File pull   (sync_interval=always)                      632712 msgs/s (   38.6 MiB/s)  batch p50= 1618.3us  p99=  1618.3us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1719029 msgs/s (  419.7 MiB/s)  batch p50=   34.3us  p99=    61.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 860995 msgs/s (  210.2 MiB/s)  batch p50=   72.7us  p99=   100.9us
  nats JS Memory pub  (bounded stream, pipelined)                 329653 msgs/s (   80.5 MiB/s)  batch p50=  166.2us  p99=   854.7us
  rvisor Ring append  (WAL buffered, durable=true)               1361925 msgs/s (  332.5 MiB/s)  batch p50=   43.1us  p99=    75.8us
  nats JS File pub    (default sync=2m, buffered)                 275520 msgs/s (   67.3 MiB/s)  batch p50=  218.5us  p99=   594.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               286187 msgs/s (   69.9 MiB/s)  batch p50=  218.8us  p99=   248.8us
  nats JS File pub    (sync_interval=always fsync)                  8440 msgs/s (    2.1 MiB/s)  batch p50= 7537.1us  p99=  7556.3us
  rvisor Ring fetch   (mem, durable=false)                       2211756 msgs/s (  540.0 MiB/s)  batch p50=   27.1us  p99=    44.6us
  nats JS Memory pull (ack_policy=none)                           375544 msgs/s (   91.7 MiB/s)  batch p50=  159.4us  p99=   514.0us
  rvisor Ring fetch   (WAL buffered)                             2208401 msgs/s (  539.2 MiB/s)  batch p50=   27.1us  p99=    44.9us
  nats JS File pull   (default sync=2m)                           318352 msgs/s (   77.7 MiB/s)  batch p50=  181.7us  p99=   234.8us
  rvisor Ring fetch   (WAL fdatasync)                            2009370 msgs/s (  490.6 MiB/s)  batch p50=   28.5us  p99=    44.3us
  nats JS File pull   (sync_interval=always)                      308130 msgs/s (   75.2 MiB/s)  batch p50=  207.0us  p99=   218.5us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3141342 msgs/s (  766.9 MiB/s)  batch p50=   74.1us  p99=   277.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1256606 msgs/s (  306.8 MiB/s)  batch p50=  198.4us  p99=   249.1us
  nats JS Memory pub  (bounded stream, pipelined)                 431793 msgs/s (  105.4 MiB/s)  batch p50=  509.9us  p99=  1578.4us
  rvisor Ring append  (WAL buffered, durable=true)               2014651 msgs/s (  491.9 MiB/s)  batch p50=  120.1us  p99=   283.3us
  nats JS File pub    (default sync=2m, buffered)                 328065 msgs/s (   80.1 MiB/s)  batch p50=  716.8us  p99=  1360.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               800773 msgs/s (  195.5 MiB/s)  batch p50=  309.9us  p99=   351.6us
  nats JS File pub    (sync_interval=always fsync)                  8289 msgs/s (    2.0 MiB/s)  batch p50=30707.6us  p99= 30707.6us
  rvisor Ring fetch   (mem, durable=false)                       4414823 msgs/s ( 1077.8 MiB/s)  batch p50=   49.8us  p99=    77.2us
  nats JS Memory pull (ack_policy=none)                           578633 msgs/s (  141.3 MiB/s)  batch p50=  392.0us  p99=  1154.0us
  rvisor Ring fetch   (WAL buffered)                             4473182 msgs/s ( 1092.1 MiB/s)  batch p50=   49.5us  p99=    67.1us
  nats JS File pull   (default sync=2m)                           484829 msgs/s (  118.4 MiB/s)  batch p50=  444.8us  p99=   804.3us
  rvisor Ring fetch   (WAL fdatasync)                            4458979 msgs/s ( 1088.6 MiB/s)  batch p50=   49.4us  p99=    69.5us
  nats JS File pull   (sync_interval=always)                      321635 msgs/s (   78.5 MiB/s)  batch p50=  436.6us  p99=   436.6us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4310250 msgs/s ( 1052.3 MiB/s)  batch p50=  204.2us  p99=   577.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1551677 msgs/s (  378.8 MiB/s)  batch p50=  639.6us  p99=   704.6us
  nats JS Memory pub  (bounded stream, pipelined)                 473444 msgs/s (  115.6 MiB/s)  batch p50= 1802.7us  p99=  3196.0us
  rvisor Ring append  (WAL buffered, durable=true)               2654160 msgs/s (  648.0 MiB/s)  batch p50=  334.1us  p99=   591.0us
  nats JS File pub    (default sync=2m, buffered)                 349414 msgs/s (   85.3 MiB/s)  batch p50= 2914.6us  p99=  3575.6us
  rvisor Ring append  (WAL fdatasync, durable=true)              1396036 msgs/s (  340.8 MiB/s)  batch p50=  712.5us  p99=  1055.2us
  nats JS File pub    (sync_interval=always fsync)                  8303 msgs/s (    2.0 MiB/s)  batch p50=123329.1us  p99=123329.1us
  rvisor Ring fetch   (mem, durable=false)                       6173912 msgs/s ( 1507.3 MiB/s)  batch p50=  125.2us  p99=   162.1us
  nats JS Memory pull (ack_policy=none)                           718556 msgs/s (  175.4 MiB/s)  batch p50= 1342.9us  p99=  1658.4us
  rvisor Ring fetch   (WAL buffered)                             6239819 msgs/s ( 1523.4 MiB/s)  batch p50=  126.0us  p99=   144.7us
  nats JS File pull   (default sync=2m)                           540125 msgs/s (  131.9 MiB/s)  batch p50= 1599.0us  p99=  2255.0us
  rvisor Ring fetch   (WAL fdatasync)                            5599952 msgs/s ( 1367.2 MiB/s)  batch p50=  149.8us  p99=   214.7us
  nats JS File pull   (sync_interval=always)                      380330 msgs/s (   92.9 MiB/s)  batch p50= 2692.2us  p99=  2692.2us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        919893 msgs/s (  898.3 MiB/s)  batch p50=   66.5us  p99=    98.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 703178 msgs/s (  686.7 MiB/s)  batch p50=   90.4us  p99=   119.6us
  nats JS Memory pub  (bounded stream, pipelined)                 244121 msgs/s (  238.4 MiB/s)  batch p50=  233.4us  p99=   734.3us
  rvisor Ring append  (WAL buffered, durable=true)                547733 msgs/s (  534.9 MiB/s)  batch p50=  112.0us  p99=   193.1us
  nats JS File pub    (default sync=2m, buffered)                 207857 msgs/s (  203.0 MiB/s)  batch p50=  276.1us  p99=   765.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               198764 msgs/s (  194.1 MiB/s)  batch p50=  314.2us  p99=   358.6us
  nats JS File pub    (sync_interval=always fsync)                  7870 msgs/s (    7.7 MiB/s)  batch p50= 8155.2us  p99=  8189.6us
  rvisor Ring fetch   (mem, durable=false)                       1336274 msgs/s ( 1305.0 MiB/s)  batch p50=   44.8us  p99=    68.6us
  nats JS Memory pull (ack_policy=none)                           301637 msgs/s (  294.6 MiB/s)  batch p50=  207.4us  p99=   349.9us
  rvisor Ring fetch   (WAL buffered)                             1351071 msgs/s ( 1319.4 MiB/s)  batch p50=   44.3us  p99=    69.1us
  nats JS File pull   (default sync=2m)                           253595 msgs/s (  247.7 MiB/s)  batch p50=  209.0us  p99=   723.9us
  rvisor Ring fetch   (WAL fdatasync)                            1354395 msgs/s ( 1322.7 MiB/s)  batch p50=   42.8us  p99=    60.5us
  nats JS File pull   (sync_interval=always)                      224993 msgs/s (  219.7 MiB/s)  batch p50=  239.9us  p99=   244.0us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1386795 msgs/s ( 1354.3 MiB/s)  batch p50=  172.5us  p99=   339.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1077435 msgs/s ( 1052.2 MiB/s)  batch p50=  234.6us  p99=   273.9us
  nats JS Memory pub  (bounded stream, pipelined)                 339065 msgs/s (  331.1 MiB/s)  batch p50=  642.6us  p99=  1616.5us
  rvisor Ring append  (WAL buffered, durable=true)                720631 msgs/s (  703.7 MiB/s)  batch p50=  341.3us  p99=   497.1us
  nats JS File pub    (default sync=2m, buffered)                 256474 msgs/s (  250.5 MiB/s)  batch p50=  893.8us  p99=  1677.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               386661 msgs/s (  377.6 MiB/s)  batch p50=  666.3us  p99=   765.0us
  nats JS File pub    (sync_interval=always fsync)                  7835 msgs/s (    7.7 MiB/s)  batch p50=32674.8us  p99= 32674.8us
  rvisor Ring fetch   (mem, durable=false)                       2013860 msgs/s ( 1966.7 MiB/s)  batch p50=  114.9us  p99=   170.9us
  nats JS Memory pull (ack_policy=none)                           459563 msgs/s (  448.8 MiB/s)  batch p50=  505.1us  p99=  1293.2us
  rvisor Ring fetch   (WAL buffered)                             1960639 msgs/s ( 1914.7 MiB/s)  batch p50=  117.0us  p99=   176.6us
  nats JS File pull   (default sync=2m)                           364933 msgs/s (  356.4 MiB/s)  batch p50=  529.1us  p99=  2763.7us
  rvisor Ring fetch   (WAL fdatasync)                            1858435 msgs/s ( 1814.9 MiB/s)  batch p50=  118.8us  p99=   179.1us
  nats JS File pull   (sync_interval=always)                      253793 msgs/s (  247.8 MiB/s)  batch p50=  463.2us  p99=   463.2us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1535102 msgs/s ( 1499.1 MiB/s)  batch p50=  631.6us  p99=   814.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1269087 msgs/s ( 1239.3 MiB/s)  batch p50=  740.2us  p99=  1051.8us
  nats JS Memory pub  (bounded stream, pipelined)                 388750 msgs/s (  379.6 MiB/s)  batch p50= 2329.2us  p99=  3931.4us
  rvisor Ring append  (WAL buffered, durable=true)                740771 msgs/s (  723.4 MiB/s)  batch p50= 1350.1us  p99=  1479.5us
  nats JS File pub    (default sync=2m, buffered)                 305243 msgs/s (  298.1 MiB/s)  batch p50= 3292.1us  p99=  4159.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               501116 msgs/s (  489.4 MiB/s)  batch p50= 2005.2us  p99=  2405.3us
  nats JS File pub    (sync_interval=always fsync)                  7720 msgs/s (    7.5 MiB/s)  batch p50=132648.6us  p99=132648.6us
  rvisor Ring fetch   (mem, durable=false)                       2252172 msgs/s ( 2199.4 MiB/s)  batch p50=  370.0us  p99=   475.9us
  nats JS Memory pull (ack_policy=none)                           603429 msgs/s (  589.3 MiB/s)  batch p50= 1575.6us  p99=  1979.7us
  rvisor Ring fetch   (WAL buffered)                             2131523 msgs/s ( 2081.6 MiB/s)  batch p50=  385.8us  p99=   495.1us
  nats JS File pull   (default sync=2m)                           411912 msgs/s (  402.3 MiB/s)  batch p50= 1893.3us  p99=  3992.6us
  rvisor Ring fetch   (WAL fdatasync)                            2011586 msgs/s ( 1964.4 MiB/s)  batch p50=  449.0us  p99=   598.3us
  nats JS File pull   (sync_interval=always)                      252509 msgs/s (  246.6 MiB/s)  batch p50= 4055.1us  p99=  4055.1us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        385125 msgs/s ( 1504.4 MiB/s)  batch p50=  159.7us  p99=   219.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 388877 msgs/s ( 1519.0 MiB/s)  batch p50=  156.1us  p99=   237.1us
  nats JS Memory pub  (bounded stream, pipelined)                 149803 msgs/s (  585.2 MiB/s)  batch p50=  353.0us  p99=  1051.3us
  rvisor Ring append  (WAL buffered, durable=true)                179243 msgs/s (  700.2 MiB/s)  batch p50=  347.7us  p99=   386.5us
  nats JS File pub    (default sync=2m, buffered)                 124589 msgs/s (  486.7 MiB/s)  batch p50=  456.5us  p99=  1235.3us
  rvisor Ring append  (WAL fdatasync, durable=true)                98982 msgs/s (  386.6 MiB/s)  batch p50=  648.2us  p99=   672.0us
  nats JS File pub    (sync_interval=always fsync)                  6572 msgs/s (   25.7 MiB/s)  batch p50= 9739.1us  p99=  9771.4us
  rvisor Ring fetch   (mem, durable=false)                        558895 msgs/s ( 2183.2 MiB/s)  batch p50=  107.0us  p99=   139.7us
  nats JS Memory pull (ack_policy=none)                           175015 msgs/s (  683.7 MiB/s)  batch p50=  361.1us  p99=   610.8us
  rvisor Ring fetch   (WAL buffered)                              559747 msgs/s ( 2186.5 MiB/s)  batch p50=  107.7us  p99=   141.0us
  nats JS File pull   (default sync=2m)                           166446 msgs/s (  650.2 MiB/s)  batch p50=  280.1us  p99=  1687.9us
  rvisor Ring fetch   (WAL fdatasync)                             648516 msgs/s ( 2533.3 MiB/s)  batch p50=   88.8us  p99=   112.7us
  nats JS File pull   (sync_interval=always)                      162381 msgs/s (  634.3 MiB/s)  batch p50=  308.1us  p99=   340.1us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        426998 msgs/s ( 1668.0 MiB/s)  batch p50=  591.8us  p99=   713.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 571951 msgs/s ( 2234.2 MiB/s)  batch p50=  431.0us  p99=   550.4us
  nats JS Memory pub  (bounded stream, pipelined)                 187582 msgs/s (  732.7 MiB/s)  batch p50= 1238.5us  p99=  2184.2us
  rvisor Ring append  (WAL buffered, durable=true)                195684 msgs/s (  764.4 MiB/s)  batch p50= 1287.8us  p99=  1372.7us
  nats JS File pub    (default sync=2m, buffered)                 175196 msgs/s (  684.4 MiB/s)  batch p50= 1358.3us  p99=  2037.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               132326 msgs/s (  516.9 MiB/s)  batch p50= 1927.4us  p99=  2020.9us
  nats JS File pub    (sync_interval=always fsync)                  6555 msgs/s (   25.6 MiB/s)  batch p50=38638.5us  p99= 38638.5us
  rvisor Ring fetch   (mem, durable=false)                        625427 msgs/s ( 2443.1 MiB/s)  batch p50=  384.3us  p99=   481.9us
  nats JS Memory pull (ack_policy=none)                           242038 msgs/s (  945.5 MiB/s)  batch p50= 1076.5us  p99=  1355.3us
  rvisor Ring fetch   (WAL buffered)                              636955 msgs/s ( 2488.1 MiB/s)  batch p50=  348.5us  p99=   510.6us
  nats JS File pull   (default sync=2m)                           218587 msgs/s (  853.9 MiB/s)  batch p50=  753.9us  p99=  2481.0us
  rvisor Ring fetch   (WAL fdatasync)                             634213 msgs/s ( 2477.4 MiB/s)  batch p50=  358.8us  p99=   454.6us
  nats JS File pull   (sync_interval=always)                      130125 msgs/s (  508.3 MiB/s)  batch p50= 1512.7us  p99=  1512.7us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        385438 msgs/s ( 1505.6 MiB/s)  batch p50= 2667.0us  p99=  2726.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 545916 msgs/s ( 2132.5 MiB/s)  batch p50= 1743.2us  p99=  2305.0us
  nats JS Memory pub  (bounded stream, pipelined)                 203768 msgs/s (  796.0 MiB/s)  batch p50= 5106.5us  p99=  6201.5us
  rvisor Ring append  (WAL buffered, durable=true)                182570 msgs/s (  713.2 MiB/s)  batch p50= 5664.5us  p99=  5764.2us
  nats JS File pub    (default sync=2m, buffered)                 181288 msgs/s (  708.2 MiB/s)  batch p50= 5558.6us  p99=  6258.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               127358 msgs/s (  497.5 MiB/s)  batch p50= 8013.7us  p99=  8211.2us
  nats JS File pub    (sync_interval=always fsync)                  6038 msgs/s (   23.6 MiB/s)  batch p50=169601.8us  p99=169601.8us
  rvisor Ring fetch   (mem, durable=false)                        473470 msgs/s ( 1849.5 MiB/s)  batch p50= 1564.2us  p99=  2116.6us
  nats JS Memory pull (ack_policy=none)                           263268 msgs/s ( 1028.4 MiB/s)  batch p50= 3923.1us  p99=  4255.8us
  rvisor Ring fetch   (WAL buffered)                              431970 msgs/s ( 1687.4 MiB/s)  batch p50= 1670.5us  p99=  2237.8us
  nats JS File pull   (default sync=2m)                           240897 msgs/s (  941.0 MiB/s)  batch p50= 3888.5us  p99=  4037.9us
  rvisor Ring fetch   (WAL fdatasync)                             578481 msgs/s ( 2259.7 MiB/s)  batch p50= 1589.6us  p99=  2181.6us
  nats JS File pull   (sync_interval=always)                      163844 msgs/s (  640.0 MiB/s)  batch p50= 6249.5us  p99=  6249.5us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                13637874 msgs/s (  832.4 MiB/s)  wave p50=  555.4us  p99=  1183.8us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2402193 msgs/s ( 2345.9 MiB/s)  wave p50=  584.8us  p99=  1425.2us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   957702 msgs/s | put=  2611553 (p50=  23.0us) | consume=  1512282 (p50=  25.5us, p99=   44.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   688413 msgs/s | put=  2395066 (p50=  26.0us) | consume=   966099 (p50=  51.4us, p99=   76.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   201580 msgs/s | put=   355466 (p50= 157.0us) | consume=   465637 (p50= 130.8us, p99=  407.8us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   119331 msgs/s | put=   334650 (p50= 161.2us) | consume=   185464 (p50= 317.9us, p99=  957.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   877592 msgs/s | put=  2645017 (p50=  23.0us) | consume=  1313348 (p50= 132.4us, p99= 3798.8us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   117278 msgs/s | put=   346893 (p50= 159.0us) | consume=   177178 (p50=1319.6us, p99= 3123.3us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2102612 msgs/s | put=  7533760 (p50=  31.6us) | consume=  2916617 (p50=  41.5us, p99=   62.4us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1516507 msgs/s | put=  7240683 (p50=  33.4us) | consume=  1918276 (p50=  86.9us, p99=  122.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   264703 msgs/s | put=   425361 (p50= 497.6us) | consume=   700833 (p50= 337.7us, p99=  424.6us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   158511 msgs/s | put=   431057 (p50= 476.4us) | consume=   250701 (p50= 937.6us, p99= 1890.0us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1543712 msgs/s | put=  7640537 (p50=  31.7us) | consume=  1934579 (p50= 343.7us, p99= 2897.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   129684 msgs/s | put=   417439 (p50= 499.0us) | consume=   188129 (p50=5290.3us, p99= 8334.0us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   497161 msgs/s | put=  1461220 (p50=  42.5us) | consume=   753545 (p50=  48.7us, p99=   69.9us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   404568 msgs/s | put=  1493220 (p50=  41.5us) | consume=   554915 (p50=  77.5us, p99=  103.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   123583 msgs/s | put=   220979 (p50= 251.6us) | consume=   280392 (p50= 215.6us, p99=  416.5us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    91927 msgs/s | put=   243033 (p50= 226.6us) | consume=   147851 (p50= 397.3us, p99= 1101.8us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   522127 msgs/s | put=  1440814 (p50=  42.5us) | consume=   818873 (p50= 171.2us, p99= 4416.4us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    93667 msgs/s | put=   211035 (p50= 267.9us) | consume=   168420 (p50=1403.6us, p99= 2703.0us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   963497 msgs/s | put=  3146309 (p50=  77.4us) | consume=  1388785 (p50= 110.1us, p99=  138.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   855998 msgs/s | put=  2378134 (p50= 106.1us) | consume=  1337383 (p50= 146.6us, p99=  199.9us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   182230 msgs/s | put=   291696 (p50= 757.9us) | consume=   485592 (p50= 508.0us, p99=  969.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   128863 msgs/s | put=   314713 (p50= 666.1us) | consume=   218212 (p50=1065.8us, p99= 2088.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   936882 msgs/s | put=  2088741 (p50= 117.2us) | consume=  1698911 (p50= 481.3us, p99= 1318.0us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   115943 msgs/s | put=   303049 (p50= 742.9us) | consume=   187788 (p50=5446.0us, p99= 7190.9us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 16.96s
```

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

#### Trial 1, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/763dcfa6cc19c331/out/comparator_bench-763dcfa6cc19c331)

running 5 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              44788 ops/s     op p50=   23.0us  p99=    37.1us
  valkey SET      (64B, 1c, P=1, mem)                              44418 ops/s     op p50=   21.8us  p99=    40.1us
  rvisor DictGet  (64B, 1c, P=1, mem)                              48282 ops/s     op p50=   19.7us  p99=    35.7us
  valkey GET      (64B, 1c, P=1, mem)                              38524 ops/s     op p50=   25.4us  p99=    41.5us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1417522 ops/s     wave p50=   43.7us  p99=    63.4us
  valkey SET      (64B, 1c, P=64, mem)                           1012021 ops/s     wave p50=   61.8us  p99=    85.7us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1703684 ops/s     wave p50=   36.1us  p99=    58.5us
  valkey GET      (64B, 1c, P=64, mem)                           1170618 ops/s     wave p50=   53.9us  p99=    76.7us
  rvisor DictPut  (64B, 16c, P=1, mem)                            196916 ops/s     op p50=   61.9us  p99=   161.6us
  valkey SET      (64B, 16c, P=1, mem)                            112897 ops/s     op p50=  136.9us  p99=   253.5us
  rvisor DictGet  (64B, 16c, P=1, mem)                            200616 ops/s     op p50=   41.3us  p99=   202.6us
  valkey GET      (64B, 16c, P=1, mem)                            115278 ops/s     op p50=  134.5us  p99=   246.3us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1647924 ops/s     wave p50=  128.4us  p99=   358.2us
  valkey SET      (64B, 16c, P=16, mem)                           958119 ops/s     wave p50=  247.2us  p99=   474.8us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2176012 ops/s     wave p50=   57.7us  p99=   301.1us
  valkey GET      (64B, 16c, P=16, mem)                          1079161 ops/s     wave p50=  220.6us  p99=   420.7us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            42213 ops/s     op p50=   23.3us  p99=    36.7us
  valkey SET      (1024B, 1c, P=1, mem)                            44107 ops/s     op p50=   22.0us  p99=    38.5us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            48377 ops/s     op p50=   20.1us  p99=    33.7us
  valkey GET      (1024B, 1c, P=1, mem)                            38617 ops/s     op p50=   25.5us  p99=    41.5us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1033735 ops/s     wave p50=   60.3us  p99=    83.0us
  valkey SET      (1024B, 1c, P=64, mem)                          665033 ops/s     wave p50=   94.2us  p99=   116.5us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1239202 ops/s     wave p50=   50.1us  p99=    73.6us
  valkey GET      (1024B, 1c, P=64, mem)                          958125 ops/s     wave p50=   65.0us  p99=    91.9us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          180040 ops/s     op p50=   60.0us  p99=   188.5us
  valkey SET      (1024B, 16c, P=1, mem)                          109685 ops/s     op p50=  140.5us  p99=   255.9us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          217211 ops/s     op p50=   52.3us  p99=   158.6us
  valkey GET      (1024B, 16c, P=1, mem)                          110708 ops/s     op p50=  140.1us  p99=   253.7us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1366621 ops/s     wave p50=  138.7us  p99=   442.7us
  valkey SET      (1024B, 16c, P=16, mem)                         807948 ops/s     wave p50=  290.4us  p99=   557.4us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2039727 ops/s     wave p50=  100.4us  p99=   269.0us
  valkey GET      (1024B, 16c, P=16, mem)                         808504 ops/s     wave p50=  301.7us  p99=   551.5us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1835769 keys/s    batch p50=   33.7us  p99=    53.3us
  valkey MSET     (64B, 1c, B=64, mem)                           1660140 keys/s    batch p50=   36.7us  p99=    62.9us
  rvisor DictGet  (64B, 1c, B=64, mem)                           1985330 keys/s    batch p50=   31.4us  p99=    50.5us
  valkey MGET     (64B, 1c, B=64, mem)                           1779952 keys/s    batch p50=   35.8us  p99=    56.3us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2980638 keys/s    batch p50=  345.5us  p99=  1281.7us
  valkey MSET     (64B, 16c, B=64, mem)                          3073284 keys/s    batch p50=  305.5us  p99=   588.6us
  rvisor DictGet  (64B, 16c, B=64, mem)                          7091998 keys/s    batch p50=   88.9us  p99=   308.1us
  valkey MGET     (64B, 16c, B=64, mem)                          3798159 keys/s    batch p50=  253.4us  p99=   408.1us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1196855 keys/s    batch p50=   51.8us  p99=    73.7us
  valkey MSET     (1024B, 1c, B=64, mem)                         1135807 keys/s    batch p50=   54.5us  p99=    75.0us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1341263 keys/s    batch p50=   46.5us  p99=    64.0us
  valkey MGET     (1024B, 1c, B=64, mem)                         1337816 keys/s    batch p50=   46.8us  p99=    67.3us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2100209 keys/s    batch p50=  325.2us  p99=  1943.7us
  valkey MSET     (1024B, 16c, B=64, mem)                        1510406 keys/s    batch p50=  680.9us  p99=   732.4us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3020698 keys/s    batch p50=  251.5us  p99=   747.2us
  valkey MGET     (1024B, 16c, B=64, mem)                        1803200 keys/s    batch p50=  551.9us  p99=   806.5us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    45693 ops/s     op p50=   20.6us  p99=    36.4us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     39871 ops/s     op p50=   24.8us  p99=    43.0us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     7208 ops/s     op p50=  135.0us  p99=   183.5us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    41073 ops/s     op p50=   25.2us  p99=    40.4us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                6963 ops/s     op p50=  140.0us  p99=   180.8us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  198851 ops/s     op p50=   65.5us  p99=   147.8us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   156398 ops/s     op p50=   92.4us  p99=   295.3us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   50232 ops/s     op p50=  294.5us  p99=   553.4us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  113437 ops/s     op p50=  136.4us  p99=   252.2us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              51786 ops/s     op p50=  284.6us  p99=   559.9us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1224854 keys/s    batch p50=  836.5us  p99=  1076.1us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1381382 keys/s    batch p50=  694.7us  p99=  1288.9us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 49828 ops/s     op p50=   19.6us  p99=    34.5us
  valkey INCRBY     (1c, P=1, mem)                                 38762 ops/s     op p50=   25.3us  p99=    40.6us
  rvisor CounterAdd (1c, P=64, mem)                              2023632 ops/s     wave p50=   30.5us  p99=    49.8us
  valkey INCRBY     (1c, P=64, mem)                              1223652 ops/s     wave p50=   50.7us  p99=    72.7us
  rvisor CounterAdd (16c, P=1, mem)                               237631 ops/s     op p50=   51.8us  p99=   151.8us
  valkey INCRBY     (16c, P=1, mem)                               115719 ops/s     op p50=  134.0us  p99=   244.7us
  rvisor CounterAdd (16c, P=16, mem)                             2479884 ops/s     wave p50=   79.2us  p99=   226.5us
  valkey INCRBY     (16c, P=16, mem)                             1096655 ops/s     wave p50=  218.2us  p99=   415.1us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        7174 ops/s     op p50=  135.3us  p99=   176.5us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   7275 ops/s     op p50=  135.5us  p99=   156.5us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      52439 ops/s     op p50=  280.9us  p99=   544.8us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 54805 ops/s     op p50=  265.6us  p99=   500.7us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    538589 ops/s     wave p50=  360.0us  p99=   616.1us
  valkey INCRBY     (16c, P=16, appendfsync=always)               403451 ops/s     wave p50=  535.9us  p99=   965.9us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             49447 ops/s     op p50=   19.6us  p99=    35.6us
  valkey Lua EVAL bound (1c, P=1, mem)                             31245 ops/s     op p50=   31.1us  p99=    51.7us
  rvisor BoundedCounter (16c, P=1, mem)                           209816 ops/s     op p50=   50.9us  p99=   180.4us
  valkey Lua EVAL bound (16c, P=1, mem)                            77455 ops/s     op p50=  195.2us  p99=   366.3us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   14107 cycles/s  cycle p50=   69.3us  p99=    91.4us
  rvisor Lock (1c, WAL buffered)                                   15541 cycles/s  cycle p50=   62.5us  p99=    89.1us
  rvisor Lock (1c, WAL fdatasync)                                   3300 cycles/s  cycle p50=  301.5us  p99=   339.1us
  valkey Lock (1c, appendonly=no)                                  11942 cycles/s  cycle p50=   82.0us  p99=   106.0us
  valkey Lock (1c, appendfsync=always)                              3038 cycles/s  cycle p50=  323.8us  p99=   372.8us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  70775 cycles/s  cycle p50=  216.4us  p99=   365.0us
  rvisor Lock (16c, WAL buffered)                                  65368 cycles/s  cycle p50=  236.8us  p99=   384.8us
  rvisor Lock (16c, WAL fdatasync)                                 20053 cycles/s  cycle p50=  700.0us  p99=  1175.9us
  valkey Lock (16c, appendonly=no)                                 33492 cycles/s  cycle p50=  466.8us  p99=   639.6us
  valkey Lock (16c, appendfsync=always)                            16400 cycles/s  cycle p50=  918.5us  p99=  1400.7us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2215108 msgs/s (  135.2 MiB/s)  batch p50=   27.9us  p99=    50.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 861207 msgs/s (   52.6 MiB/s)  batch p50=   71.6us  p99=   103.6us
  nats JS Memory pub  (bounded stream, pipelined)                 373827 msgs/s (   22.8 MiB/s)  batch p50=  150.3us  p99=   635.9us
  rvisor Ring append  (WAL buffered, durable=true)               1920197 msgs/s (  117.2 MiB/s)  batch p50=   32.0us  p99=    53.1us
  nats JS File pub    (default sync=2m, buffered)                 296827 msgs/s (   18.1 MiB/s)  batch p50=  206.0us  p99=   485.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               330741 msgs/s (   20.2 MiB/s)  batch p50=  189.0us  p99=   226.6us
  nats JS File pub    (sync_interval=always fsync)                  8437 msgs/s (    0.5 MiB/s)  batch p50= 7493.5us  p99=  7529.5us
  rvisor Ring fetch   (mem, durable=false)                       2424729 msgs/s (  148.0 MiB/s)  batch p50=   24.5us  p99=    42.1us
  nats JS Memory pull (ack_policy=none)                           447480 msgs/s (   27.3 MiB/s)  batch p50=  130.7us  p99=   359.1us
  rvisor Ring fetch   (WAL buffered)                             2337072 msgs/s (  142.6 MiB/s)  batch p50=   26.3us  p99=    41.2us
  nats JS File pull   (default sync=2m)                           367270 msgs/s (   22.4 MiB/s)  batch p50=  162.1us  p99=   223.3us
  rvisor Ring fetch   (WAL fdatasync)                            2505539 msgs/s (  152.9 MiB/s)  batch p50=   23.8us  p99=    30.6us
  nats JS File pull   (sync_interval=always)                      295047 msgs/s (   18.0 MiB/s)  batch p50=  190.5us  p99=   195.8us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5600424 msgs/s (  341.8 MiB/s)  batch p50=   36.2us  p99=    98.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                1518537 msgs/s (   92.7 MiB/s)  batch p50=  163.6us  p99=   232.2us
  nats JS Memory pub  (bounded stream, pipelined)                 453390 msgs/s (   27.7 MiB/s)  batch p50=  464.7us  p99=  1323.2us
  rvisor Ring append  (WAL buffered, durable=true)               4127845 msgs/s (  251.9 MiB/s)  batch p50=   52.3us  p99=   152.0us
  nats JS File pub    (default sync=2m, buffered)                 355963 msgs/s (   21.7 MiB/s)  batch p50=  666.9us  p99=  1386.9us
  rvisor Ring append  (WAL fdatasync, durable=true)              1030319 msgs/s (   62.9 MiB/s)  batch p50=  239.6us  p99=   298.7us
  nats JS File pub    (sync_interval=always fsync)                  8523 msgs/s (    0.5 MiB/s)  batch p50=29813.4us  p99= 29813.4us
  rvisor Ring fetch   (mem, durable=false)                       6239019 msgs/s (  380.8 MiB/s)  batch p50=   36.2us  p99=    66.4us
  nats JS Memory pull (ack_policy=none)                           589286 msgs/s (   36.0 MiB/s)  batch p50=  378.2us  p99=  1056.9us
  rvisor Ring fetch   (WAL buffered)                             6370435 msgs/s (  388.8 MiB/s)  batch p50=   35.6us  p99=    53.8us
  nats JS File pull   (default sync=2m)                           550814 msgs/s (   33.6 MiB/s)  batch p50=  415.3us  p99=   817.8us
  rvisor Ring fetch   (WAL fdatasync)                            6191019 msgs/s (  377.9 MiB/s)  batch p50=   36.3us  p99=    56.5us
  nats JS File pull   (sync_interval=always)                      483736 msgs/s (   29.5 MiB/s)  batch p50=  411.2us  p99=   411.2us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       7178443 msgs/s (  438.1 MiB/s)  batch p50=   93.7us  p99=   504.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                1872844 msgs/s (  114.3 MiB/s)  batch p50=  525.2us  p99=   707.6us
  nats JS Memory pub  (bounded stream, pipelined)                 528299 msgs/s (   32.2 MiB/s)  batch p50= 1567.1us  p99=  2694.3us
  rvisor Ring append  (WAL buffered, durable=true)               6659721 msgs/s (  406.5 MiB/s)  batch p50=  133.2us  p99=   173.0us
  nats JS File pub    (default sync=2m, buffered)                 404991 msgs/s (   24.7 MiB/s)  batch p50= 2409.2us  p99=  3149.4us
  rvisor Ring append  (WAL fdatasync, durable=true)              2522876 msgs/s (  154.0 MiB/s)  batch p50=  387.2us  p99=   580.0us
  nats JS File pub    (sync_interval=always fsync)                  8470 msgs/s (    0.5 MiB/s)  batch p50=120897.9us  p99=120897.9us
  rvisor Ring fetch   (mem, durable=false)                       9603014 msgs/s (  586.1 MiB/s)  batch p50=   84.0us  p99=    97.7us
  nats JS Memory pull (ack_policy=none)                           784250 msgs/s (   47.9 MiB/s)  batch p50= 1192.6us  p99=  1613.8us
  rvisor Ring fetch   (WAL buffered)                             9816910 msgs/s (  599.2 MiB/s)  batch p50=   88.8us  p99=   100.9us
  nats JS File pull   (default sync=2m)                           617329 msgs/s (   37.7 MiB/s)  batch p50= 1465.4us  p99=  2103.7us
  rvisor Ring fetch   (WAL fdatasync)                            9601160 msgs/s (  586.0 MiB/s)  batch p50=   87.8us  p99=   117.7us
  nats JS File pull   (sync_interval=always)                      644310 msgs/s (   39.3 MiB/s)  batch p50= 1589.0us  p99=  1589.0us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1671985 msgs/s (  408.2 MiB/s)  batch p50=   35.5us  p99=    59.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 820716 msgs/s (  200.4 MiB/s)  batch p50=   76.1us  p99=   107.6us
  nats JS Memory pub  (bounded stream, pipelined)                 319276 msgs/s (   77.9 MiB/s)  batch p50=  171.6us  p99=   686.4us
  rvisor Ring append  (WAL buffered, durable=true)               1299631 msgs/s (  317.3 MiB/s)  batch p50=   46.4us  p99=    77.5us
  nats JS File pub    (default sync=2m, buffered)                 266754 msgs/s (   65.1 MiB/s)  batch p50=  224.7us  p99=   527.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               285901 msgs/s (   69.8 MiB/s)  batch p50=  221.9us  p99=   236.8us
  nats JS File pub    (sync_interval=always fsync)                  8202 msgs/s (    2.0 MiB/s)  batch p50= 7563.1us  p99=  7990.2us
  rvisor Ring fetch   (mem, durable=false)                       2099144 msgs/s (  512.5 MiB/s)  batch p50=   28.3us  p99=    43.1us
  nats JS Memory pull (ack_policy=none)                           343011 msgs/s (   83.7 MiB/s)  batch p50=  171.9us  p99=   254.6us
  rvisor Ring fetch   (WAL buffered)                             2159916 msgs/s (  527.3 MiB/s)  batch p50=   27.9us  p99=    43.9us
  nats JS File pull   (default sync=2m)                           298761 msgs/s (   72.9 MiB/s)  batch p50=  193.4us  p99=   256.0us
  rvisor Ring fetch   (WAL fdatasync)                            2038691 msgs/s (  497.7 MiB/s)  batch p50=   28.4us  p99=    43.5us
  nats JS File pull   (sync_interval=always)                      277230 msgs/s (   67.7 MiB/s)  batch p50=  193.7us  p99=   215.3us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3111368 msgs/s (  759.6 MiB/s)  batch p50=   73.4us  p99=   277.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1232855 msgs/s (  301.0 MiB/s)  batch p50=  198.2us  p99=   237.3us
  nats JS Memory pub  (bounded stream, pipelined)                 442594 msgs/s (  108.1 MiB/s)  batch p50=  487.1us  p99=  1430.5us
  rvisor Ring append  (WAL buffered, durable=true)               1979546 msgs/s (  483.3 MiB/s)  batch p50=  121.4us  p99=   294.4us
  nats JS File pub    (default sync=2m, buffered)                 335243 msgs/s (   81.8 MiB/s)  batch p50=  702.5us  p99=  1312.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               756064 msgs/s (  184.6 MiB/s)  batch p50=  328.7us  p99=   368.8us
  nats JS File pub    (sync_interval=always fsync)                  8495 msgs/s (    2.1 MiB/s)  batch p50=29959.6us  p99= 29959.6us
  rvisor Ring fetch   (mem, durable=false)                       4428130 msgs/s ( 1081.1 MiB/s)  batch p50=   49.9us  p99=    77.8us
  nats JS Memory pull (ack_policy=none)                           579436 msgs/s (  141.5 MiB/s)  batch p50=  392.4us  p99=  1859.2us
  rvisor Ring fetch   (WAL buffered)                             4316488 msgs/s ( 1053.8 MiB/s)  batch p50=   50.9us  p99=    75.3us
  nats JS File pull   (default sync=2m)                           467416 msgs/s (  114.1 MiB/s)  batch p50=  464.1us  p99=  1081.9us
  rvisor Ring fetch   (WAL fdatasync)                            4346818 msgs/s ( 1061.2 MiB/s)  batch p50=   50.5us  p99=    78.1us
  nats JS File pull   (sync_interval=always)                      304251 msgs/s (   74.3 MiB/s)  batch p50=  442.0us  p99=   442.0us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4242500 msgs/s ( 1035.8 MiB/s)  batch p50=  202.3us  p99=   574.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1540805 msgs/s (  376.2 MiB/s)  batch p50=  628.3us  p99=   721.5us
  nats JS Memory pub  (bounded stream, pipelined)                 528500 msgs/s (  129.0 MiB/s)  batch p50= 1734.0us  p99=  2591.7us
  rvisor Ring append  (WAL buffered, durable=true)               2609092 msgs/s (  637.0 MiB/s)  batch p50=  350.0us  p99=   563.9us
  nats JS File pub    (default sync=2m, buffered)                 357281 msgs/s (   87.2 MiB/s)  batch p50= 3028.1us  p99=  3328.5us
  rvisor Ring append  (WAL fdatasync, durable=true)              1416934 msgs/s (  345.9 MiB/s)  batch p50=  704.9us  p99=  1057.0us
  nats JS File pub    (sync_interval=always fsync)                  8425 msgs/s (    2.1 MiB/s)  batch p50=121538.8us  p99=121538.8us
  rvisor Ring fetch   (mem, durable=false)                       5392612 msgs/s ( 1316.6 MiB/s)  batch p50=  147.5us  p99=   193.0us
  nats JS Memory pull (ack_policy=none)                           675700 msgs/s (  165.0 MiB/s)  batch p50= 1312.0us  p99=  2210.5us
  rvisor Ring fetch   (WAL buffered)                             6231698 msgs/s ( 1521.4 MiB/s)  batch p50=  125.7us  p99=   154.3us
  nats JS File pull   (default sync=2m)                           528295 msgs/s (  129.0 MiB/s)  batch p50= 1596.1us  p99=  2312.5us
  rvisor Ring fetch   (WAL fdatasync)                            5562391 msgs/s ( 1358.0 MiB/s)  batch p50=  152.0us  p99=   188.9us
  nats JS File pull   (sync_interval=always)                      405117 msgs/s (   98.9 MiB/s)  batch p50= 2527.5us  p99=  2527.5us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        954319 msgs/s (  932.0 MiB/s)  batch p50=   63.6us  p99=   144.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 708973 msgs/s (  692.4 MiB/s)  batch p50=   88.4us  p99=   124.7us
  nats JS Memory pub  (bounded stream, pipelined)                 248268 msgs/s (  242.4 MiB/s)  batch p50=  226.7us  p99=  1015.5us
  rvisor Ring append  (WAL buffered, durable=true)                539023 msgs/s (  526.4 MiB/s)  batch p50=  114.5us  p99=   150.8us
  nats JS File pub    (default sync=2m, buffered)                 204251 msgs/s (  199.5 MiB/s)  batch p50=  282.0us  p99=   719.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               204810 msgs/s (  200.0 MiB/s)  batch p50=  306.6us  p99=   340.0us
  nats JS File pub    (sync_interval=always fsync)                  7844 msgs/s (    7.7 MiB/s)  batch p50= 8091.3us  p99=  8260.5us
  rvisor Ring fetch   (mem, durable=false)                       1384889 msgs/s ( 1352.4 MiB/s)  batch p50=   43.2us  p99=    67.7us
  nats JS Memory pull (ack_policy=none)                           300033 msgs/s (  293.0 MiB/s)  batch p50=  208.9us  p99=   335.2us
  rvisor Ring fetch   (WAL buffered)                             1355615 msgs/s ( 1323.8 MiB/s)  batch p50=   44.3us  p99=    68.2us
  nats JS File pull   (default sync=2m)                           246116 msgs/s (  240.3 MiB/s)  batch p50=  219.2us  p99=   655.8us
  rvisor Ring fetch   (WAL fdatasync)                            1313571 msgs/s ( 1282.8 MiB/s)  batch p50=   44.1us  p99=    62.0us
  nats JS File pull   (sync_interval=always)                      145818 msgs/s (  142.4 MiB/s)  batch p50=  230.8us  p99=   242.9us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1495816 msgs/s ( 1460.8 MiB/s)  batch p50=  163.0us  p99=   331.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                1060813 msgs/s ( 1036.0 MiB/s)  batch p50=  239.1us  p99=   282.1us
  nats JS Memory pub  (bounded stream, pipelined)                 317203 msgs/s (  309.8 MiB/s)  batch p50=  703.0us  p99=  1704.2us
  rvisor Ring append  (WAL buffered, durable=true)                718686 msgs/s (  701.8 MiB/s)  batch p50=  342.9us  p99=   505.2us
  nats JS File pub    (default sync=2m, buffered)                 247090 msgs/s (  241.3 MiB/s)  batch p50=  890.0us  p99=  1653.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               396157 msgs/s (  386.9 MiB/s)  batch p50=  648.9us  p99=   719.1us
  nats JS File pub    (sync_interval=always fsync)                  7950 msgs/s (    7.8 MiB/s)  batch p50=31801.1us  p99= 31801.1us
  rvisor Ring fetch   (mem, durable=false)                       2267781 msgs/s ( 2214.6 MiB/s)  batch p50=  100.0us  p99=   133.8us
  nats JS Memory pull (ack_policy=none)                           486428 msgs/s (  475.0 MiB/s)  batch p50=  482.8us  p99=   956.7us
  rvisor Ring fetch   (WAL buffered)                             2323110 msgs/s ( 2268.7 MiB/s)  batch p50=   98.8us  p99=   127.9us
  nats JS File pull   (default sync=2m)                           365650 msgs/s (  357.1 MiB/s)  batch p50=  518.3us  p99=  2761.1us
  rvisor Ring fetch   (WAL fdatasync)                            1819085 msgs/s ( 1776.5 MiB/s)  batch p50=  123.0us  p99=   195.3us
  nats JS File pull   (sync_interval=always)                      253323 msgs/s (  247.4 MiB/s)  batch p50=  614.8us  p99=   614.8us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1443705 msgs/s ( 1409.9 MiB/s)  batch p50=  664.7us  p99=   858.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1149132 msgs/s ( 1122.2 MiB/s)  batch p50=  831.4us  p99=   941.8us
  nats JS Memory pub  (bounded stream, pipelined)                 373196 msgs/s (  364.4 MiB/s)  batch p50= 2361.1us  p99=  4156.6us
  rvisor Ring append  (WAL buffered, durable=true)                727994 msgs/s (  710.9 MiB/s)  batch p50= 1368.8us  p99=  1557.2us
  nats JS File pub    (default sync=2m, buffered)                 300291 msgs/s (  293.3 MiB/s)  batch p50= 3239.8us  p99=  3979.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               500849 msgs/s (  489.1 MiB/s)  batch p50= 2001.9us  p99=  2329.4us
  nats JS File pub    (sync_interval=always fsync)                  7980 msgs/s (    7.8 MiB/s)  batch p50=128316.8us  p99=128316.8us
  rvisor Ring fetch   (mem, durable=false)                       2146772 msgs/s ( 2096.5 MiB/s)  batch p50=  391.8us  p99=   537.9us
  nats JS Memory pull (ack_policy=none)                           591902 msgs/s (  578.0 MiB/s)  batch p50= 1608.0us  p99=  1997.6us
  rvisor Ring fetch   (WAL buffered)                             1998998 msgs/s ( 1952.1 MiB/s)  batch p50=  419.3us  p99=   492.8us
  nats JS File pull   (default sync=2m)                           409565 msgs/s (  400.0 MiB/s)  batch p50= 1787.4us  p99=  3881.9us
  rvisor Ring fetch   (WAL fdatasync)                            1894905 msgs/s ( 1850.5 MiB/s)  batch p50=  475.4us  p99=   609.1us
  nats JS File pull   (sync_interval=always)                      244478 msgs/s (  238.7 MiB/s)  batch p50= 4188.4us  p99=  4188.4us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        372843 msgs/s ( 1456.4 MiB/s)  batch p50=  165.6us  p99=   200.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 385335 msgs/s ( 1505.2 MiB/s)  batch p50=  162.6us  p99=   241.6us
  nats JS Memory pub  (bounded stream, pipelined)                 142508 msgs/s (  556.7 MiB/s)  batch p50=  361.7us  p99=  1127.2us
  rvisor Ring append  (WAL buffered, durable=true)                184505 msgs/s (  720.7 MiB/s)  batch p50=  339.0us  p99=   422.1us
  nats JS File pub    (default sync=2m, buffered)                 115717 msgs/s (  452.0 MiB/s)  batch p50=  448.0us  p99=  1021.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               100788 msgs/s (  393.7 MiB/s)  batch p50=  635.9us  p99=   659.3us
  nats JS File pub    (sync_interval=always fsync)                  6433 msgs/s (   25.1 MiB/s)  batch p50= 9930.5us  p99= 10000.8us
  rvisor Ring fetch   (mem, durable=false)                        538302 msgs/s ( 2102.7 MiB/s)  batch p50=  113.0us  p99=   158.5us
  nats JS Memory pull (ack_policy=none)                           184806 msgs/s (  721.9 MiB/s)  batch p50=  350.2us  p99=   415.1us
  rvisor Ring fetch   (WAL buffered)                              671377 msgs/s ( 2622.6 MiB/s)  batch p50=   89.9us  p99=   114.9us
  nats JS File pull   (default sync=2m)                           154564 msgs/s (  603.8 MiB/s)  batch p50=  292.1us  p99=  1944.9us
  rvisor Ring fetch   (WAL fdatasync)                             634681 msgs/s ( 2479.2 MiB/s)  batch p50=   90.3us  p99=   112.6us
  nats JS File pull   (sync_interval=always)                      105853 msgs/s (  413.5 MiB/s)  batch p50=  316.2us  p99=   373.0us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        395271 msgs/s ( 1544.0 MiB/s)  batch p50=  632.9us  p99=   722.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 546772 msgs/s ( 2135.8 MiB/s)  batch p50=  431.5us  p99=   638.0us
  nats JS Memory pub  (bounded stream, pipelined)                 191990 msgs/s (  750.0 MiB/s)  batch p50= 1243.5us  p99=  2136.9us
  rvisor Ring append  (WAL buffered, durable=true)                192729 msgs/s (  752.8 MiB/s)  batch p50= 1307.9us  p99=  1457.9us
  nats JS File pub    (default sync=2m, buffered)                 159429 msgs/s (  622.8 MiB/s)  batch p50= 1373.8us  p99=  2431.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               131907 msgs/s (  515.3 MiB/s)  batch p50= 1924.2us  p99=  2053.9us
  nats JS File pub    (sync_interval=always fsync)                  6575 msgs/s (   25.7 MiB/s)  batch p50=38880.5us  p99= 38880.5us
  rvisor Ring fetch   (mem, durable=false)                        515025 msgs/s ( 2011.8 MiB/s)  batch p50=  447.9us  p99=   610.6us
  nats JS Memory pull (ack_policy=none)                           264671 msgs/s ( 1033.9 MiB/s)  batch p50=  873.1us  p99=  1223.1us
  rvisor Ring fetch   (WAL buffered)                              604707 msgs/s ( 2362.1 MiB/s)  batch p50=  380.4us  p99=   491.9us
  nats JS File pull   (default sync=2m)                           234348 msgs/s (  915.4 MiB/s)  batch p50=  748.5us  p99=  2277.5us
  rvisor Ring fetch   (WAL fdatasync)                             599917 msgs/s ( 2343.4 MiB/s)  batch p50=  375.0us  p99=   489.1us
  nats JS File pull   (sync_interval=always)                      209064 msgs/s (  816.7 MiB/s)  batch p50=  793.8us  p99=   793.8us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        409092 msgs/s ( 1598.0 MiB/s)  batch p50= 2516.2us  p99=  2527.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 564458 msgs/s ( 2204.9 MiB/s)  batch p50= 1687.2us  p99=  1932.8us
  nats JS Memory pub  (bounded stream, pipelined)                 203924 msgs/s (  796.6 MiB/s)  batch p50= 4787.2us  p99=  5657.8us
  rvisor Ring append  (WAL buffered, durable=true)                184850 msgs/s (  722.1 MiB/s)  batch p50= 5534.7us  p99=  5578.7us
  nats JS File pub    (default sync=2m, buffered)                 196597 msgs/s (  768.0 MiB/s)  batch p50= 5044.3us  p99=  5841.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               129928 msgs/s (  507.5 MiB/s)  batch p50= 7884.4us  p99=  7982.2us
  nats JS File pub    (sync_interval=always fsync)                  6587 msgs/s (   25.7 MiB/s)  batch p50=155463.2us  p99=155463.2us
  rvisor Ring fetch   (mem, durable=false)                        512338 msgs/s ( 2001.3 MiB/s)  batch p50= 1490.8us  p99=  1841.6us
  nats JS Memory pull (ack_policy=none)                           268554 msgs/s ( 1049.0 MiB/s)  batch p50= 3803.3us  p99=  4421.1us
  rvisor Ring fetch   (WAL buffered)                              485393 msgs/s ( 1896.1 MiB/s)  batch p50= 1416.7us  p99=  1866.2us
  nats JS File pull   (default sync=2m)                           239759 msgs/s (  936.6 MiB/s)  batch p50= 3654.6us  p99=  4058.2us
  rvisor Ring fetch   (WAL fdatasync)                             633975 msgs/s ( 2476.5 MiB/s)  batch p50= 1459.6us  p99=  1762.1us
  nats JS File pull   (sync_interval=always)                      161572 msgs/s (  631.1 MiB/s)  batch p50= 6337.5us  p99=  6337.5us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                13652404 msgs/s (  833.3 MiB/s)  wave p50=  551.6us  p99=  1233.5us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2322872 msgs/s ( 2268.4 MiB/s)  wave p50=  606.2us  p99=  1470.0us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   947214 msgs/s | put=  2446835 (p50=  25.6us) | consume=  1545507 (p50=  25.8us, p99=   45.4us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   651579 msgs/s | put=  2425257 (p50=  25.6us) | consume=   890944 (p50=  57.4us, p99=   79.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   201121 msgs/s | put=   343169 (p50= 156.1us) | consume=   485878 (p50= 125.0us, p99=  291.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   120942 msgs/s | put=   362071 (p50= 154.6us) | consume=   181602 (p50= 318.9us, p99= 1193.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   848737 msgs/s | put=  2628491 (p50=  23.1us) | consume=  1253486 (p50= 138.8us, p99= 3679.6us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   114818 msgs/s | put=   328511 (p50= 166.8us) | consume=   176509 (p50=1360.2us, p99= 3103.9us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2036159 msgs/s | put=  7481009 (p50=  32.5us) | consume=  2797603 (p50=  44.4us, p99=   64.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1505014 msgs/s | put=  7515096 (p50=  32.7us) | consume=  1881892 (p50=  89.6us, p99=  111.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   259515 msgs/s | put=   420076 (p50= 512.4us) | consume=   678969 (p50= 355.4us, p99=  481.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   156885 msgs/s | put=   434026 (p50= 497.3us) | consume=   245694 (p50= 926.6us, p99= 2223.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1563473 msgs/s | put=  7601493 (p50=  31.7us) | consume=  1968316 (p50= 337.2us, p99= 3100.1us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   126161 msgs/s | put=   422286 (p50= 508.5us) | consume=   179910 (p50=5574.7us, p99= 8996.8us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   488939 msgs/s | put=  1408708 (p50=  43.6us) | consume=   748855 (p50=  50.5us, p99=   68.0us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   414595 msgs/s | put=  1403158 (p50=  43.5us) | consume=   588474 (p50=  74.3us, p99=   98.9us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   118228 msgs/s | put=   207865 (p50= 271.1us) | consume=   274169 (p50= 218.0us, p99=  283.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    91829 msgs/s | put=   219396 (p50= 250.8us) | consume=   157932 (p50= 372.9us, p99= 1139.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   515694 msgs/s | put=  1441121 (p50=  42.8us) | consume=   803064 (p50= 181.8us, p99= 4415.1us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    94148 msgs/s | put=   207668 (p50= 270.1us) | consume=   172229 (p50=1403.7us, p99= 2795.7us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   953713 msgs/s | put=  2049113 (p50= 120.1us) | consume=  1784067 (p50= 116.7us, p99=  148.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   788534 msgs/s | put=  3324894 (p50=  73.4us) | consume=  1033684 (p50= 164.2us, p99=  253.6us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   173618 msgs/s | put=   286760 (p50= 807.1us) | consume=   440041 (p50= 526.3us, p99= 1457.1us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   119999 msgs/s | put=   272786 (p50= 805.8us) | consume=   214246 (p50=1086.1us, p99= 1843.3us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   906006 msgs/s | put=  2974211 (p50=  80.2us) | consume=  1302895 (p50= 518.4us, p99= 2744.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   109771 msgs/s | put=   280173 (p50= 761.6us) | consume=   180483 (p50=5320.5us, p99= 7880.1us)
ok
test bench_5_durable_writes ... 
=== [5] Durable writes: rvisor WAL buffered and fdatasync vs Valkey appendfsync=always ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          43547 ops/s     op p50=   23.8us  p99=    38.9us
  CounterAdd 1c P=1   rvisor WAL fdatasync                          7107 ops/s     op p50=  139.0us  p99=   171.6us
  INCRBY     1c P=1   valkey appendfsync=always                     6960 ops/s     op p50=  141.9us  p99=   173.9us
  CounterAdd 1c P=16  rvisor WAL buffered                         515415 ops/s     wave p50=   30.0us  p99=    48.8us
  CounterAdd 1c P=16  rvisor WAL fdatasync                        111615 ops/s     wave p50=  140.4us  p99=   194.9us
  INCRBY     1c P=16  valkey appendfsync=always                    96923 ops/s     wave p50=  158.2us  p99=   221.7us
  DictPut    1c P=1   rvisor WAL buffered                          39208 ops/s     op p50=   25.0us  p99=    41.5us
  DictPut    1c P=1   rvisor WAL fdatasync                          7200 ops/s     op p50=  136.5us  p99=   183.5us
  SET        1c P=1   valkey appendfsync=always                     6864 ops/s     op p50=  143.5us  p99=   193.2us
  DictPut    1c B=64  rvisor WAL buffered                        1428049 keys/s    batch p50=   44.0us  p99=    68.2us
  DictPut    1c B=64  rvisor WAL fdatasync                        320522 keys/s    batch p50=  196.9us  p99=   227.6us
  MSET       1c B=64  valkey appendfsync=always                   309949 keys/s    batch p50=  203.3us  p99=   239.3us
  Lock       1c       rvisor WAL buffered                          15340 cyc/s     cycle p50=   61.8us  p99=    90.2us
  Lock       1c       rvisor WAL fdatasync                          3344 cyc/s     cycle p50=  299.1us  p99=   354.9us
  Lock       1c       valkey appendfsync=always                     3172 cyc/s     cycle p50=  309.1us  p99=   386.4us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        189505 ops/s     op p50=   77.4us  p99=   190.4us
  CounterAdd 16c P=1   rvisor WAL fdatasync                        52205 ops/s     op p50=  294.4us  p99=   516.5us
  INCRBY     16c P=1   valkey appendfsync=always                   54931 ops/s     op p50=  266.5us  p99=   515.2us
  CounterAdd 16c P=16  rvisor WAL buffered                       1565553 ops/s     wave p50=  125.5us  p99=   497.8us
  CounterAdd 16c P=16  rvisor WAL fdatasync                       625199 ops/s     wave p50=  364.4us  p99=   691.9us
  INCRBY     16c P=16  valkey appendfsync=always                  469819 ops/s     wave p50=  492.2us  p99=   953.4us
  DictPut    16c P=1   rvisor WAL buffered                        153840 ops/s     op p50=   87.3us  p99=   296.8us
  DictPut    16c P=1   rvisor WAL fdatasync                        48893 ops/s     op p50=  316.4us  p99=   588.9us
  SET        16c P=1   valkey appendfsync=always                   50876 ops/s     op p50=  289.0us  p99=   571.5us
  DictPut    16c B=64  rvisor WAL buffered                       2174737 keys/s    batch p50=  464.0us  p99=  1767.5us
  DictPut    16c B=64  rvisor WAL fdatasync                      1169102 keys/s    batch p50=  879.1us  p99=  1169.8us
  MSET       16c B=64  valkey appendfsync=always                 1406529 keys/s    batch p50=  646.8us  p99=  1264.7us
  Lock       16c       rvisor WAL buffered                         62870 cyc/s     cycle p50=  208.9us  p99=   464.5us
  Lock       16c       rvisor WAL fdatasync                        21599 cyc/s     cycle p50=  682.1us  p99=  1097.3us
  Lock       16c       valkey appendfsync=always                   17222 cyc/s     cycle p50=  874.8us  p99=  1335.6us
ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 21.20s

step=comparator-1 exit=0
```

#### Trial 2, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/763dcfa6cc19c331/out/comparator_bench-763dcfa6cc19c331)

running 5 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              48729 ops/s     op p50=   20.0us  p99=    35.7us
  valkey SET      (64B, 1c, P=1, mem)                              41569 ops/s     op p50=   22.2us  p99=    39.8us
  rvisor DictGet  (64B, 1c, P=1, mem)                              42778 ops/s     op p50=   23.0us  p99=    37.5us
  valkey GET      (64B, 1c, P=1, mem)                              41954 ops/s     op p50=   24.8us  p99=    39.5us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1377403 ops/s     wave p50=   46.0us  p99=    66.1us
  valkey SET      (64B, 1c, P=64, mem)                           1009422 ops/s     wave p50=   62.0us  p99=    86.2us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1683272 ops/s     wave p50=   37.4us  p99=    54.1us
  valkey GET      (64B, 1c, P=64, mem)                           1192915 ops/s     wave p50=   53.4us  p99=    75.1us
  rvisor DictPut  (64B, 16c, P=1, mem)                            212199 ops/s     op p50=   62.6us  p99=   152.9us
  valkey SET      (64B, 16c, P=1, mem)                            113478 ops/s     op p50=  136.3us  p99=   249.2us
  rvisor DictGet  (64B, 16c, P=1, mem)                            204315 ops/s     op p50=   57.3us  p99=   156.0us
  valkey GET      (64B, 16c, P=1, mem)                            114616 ops/s     op p50=  135.0us  p99=   244.8us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1496841 ops/s     wave p50=  137.7us  p99=   334.9us
  valkey SET      (64B, 16c, P=16, mem)                           941896 ops/s     wave p50=  252.0us  p99=   478.2us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2318230 ops/s     wave p50=   69.9us  p99=   293.2us
  valkey GET      (64B, 16c, P=16, mem)                          1069286 ops/s     wave p50=  227.3us  p99=   424.5us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            46670 ops/s     op p50=   20.7us  p99=    37.9us
  valkey SET      (1024B, 1c, P=1, mem)                            40196 ops/s     op p50=   25.4us  p99=    41.7us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            47469 ops/s     op p50=   20.4us  p99=    37.0us
  valkey GET      (1024B, 1c, P=1, mem)                            38188 ops/s     op p50=   25.6us  p99=    42.0us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1014927 ops/s     wave p50=   61.1us  p99=    85.3us
  valkey SET      (1024B, 1c, P=64, mem)                          584818 ops/s     wave p50=  110.8us  p99=   139.8us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1236999 ops/s     wave p50=   50.3us  p99=    73.0us
  valkey GET      (1024B, 1c, P=64, mem)                          940504 ops/s     wave p50=   66.0us  p99=    92.0us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          206077 ops/s     op p50=   54.2us  p99=   188.0us
  valkey SET      (1024B, 16c, P=1, mem)                          106634 ops/s     op p50=  144.4us  p99=   263.0us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          210223 ops/s     op p50=   52.1us  p99=   176.8us
  valkey GET      (1024B, 16c, P=1, mem)                          108467 ops/s     op p50=  142.7us  p99=   259.6us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1337938 ops/s     wave p50=  161.9us  p99=   453.8us
  valkey SET      (1024B, 16c, P=16, mem)                         791349 ops/s     wave p50=  298.9us  p99=   571.8us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2041967 ops/s     wave p50=   60.9us  p99=   314.4us
  valkey GET      (1024B, 16c, P=16, mem)                         790642 ops/s     wave p50=  308.9us  p99=   568.3us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1690543 keys/s    batch p50=   37.3us  p99=    57.2us
  valkey MSET     (64B, 1c, B=64, mem)                           1542008 keys/s    batch p50=   40.5us  p99=    67.3us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2096413 keys/s    batch p50=   29.2us  p99=    50.5us
  valkey MGET     (64B, 1c, B=64, mem)                           1694981 keys/s    batch p50=   36.8us  p99=    56.6us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2948003 keys/s    batch p50=  348.6us  p99=  1378.1us
  valkey MSET     (64B, 16c, B=64, mem)                          3004104 keys/s    batch p50=  311.3us  p99=   599.1us
  rvisor DictGet  (64B, 16c, B=64, mem)                          7003471 keys/s    batch p50=  107.8us  p99=   266.8us
  valkey MGET     (64B, 16c, B=64, mem)                          3750992 keys/s    batch p50=  255.4us  p99=   415.4us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1164679 keys/s    batch p50=   53.4us  p99=    79.9us
  valkey MSET     (1024B, 1c, B=64, mem)                         1101193 keys/s    batch p50=   56.1us  p99=    82.6us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1304250 keys/s    batch p50=   47.8us  p99=    68.3us
  valkey MGET     (1024B, 1c, B=64, mem)                         1294538 keys/s    batch p50=   47.8us  p99=    72.4us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2057819 keys/s    batch p50=  358.9us  p99=  1884.4us
  valkey MSET     (1024B, 16c, B=64, mem)                        1510698 keys/s    batch p50=  681.2us  p99=   728.5us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3097090 keys/s    batch p50=  255.2us  p99=   650.3us
  valkey MGET     (1024B, 16c, B=64, mem)                        1838831 keys/s    batch p50=  540.9us  p99=   787.3us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    48339 ops/s     op p50=   20.1us  p99=    36.2us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     41923 ops/s     op p50=   22.7us  p99=    41.1us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     6832 ops/s     op p50=  143.2us  p99=   191.6us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    37933 ops/s     op p50=   25.8us  p99=    43.0us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                6998 ops/s     op p50=  138.6us  p99=   186.3us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  216190 ops/s     op p50=   52.3us  p99=   177.4us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   149697 ops/s     op p50=   95.8us  p99=   300.5us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   49646 ops/s     op p50=  299.2us  p99=   567.6us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  113083 ops/s     op p50=  136.9us  p99=   246.8us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              50641 ops/s     op p50=  289.5us  p99=   544.9us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1215799 keys/s    batch p50=  839.6us  p99=  1125.4us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1367060 keys/s    batch p50=  662.0us  p99=  1281.8us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 46750 ops/s     op p50=   20.2us  p99=    35.9us
  valkey INCRBY     (1c, P=1, mem)                                 39249 ops/s     op p50=   25.2us  p99=    40.7us
  rvisor CounterAdd (1c, P=64, mem)                              1989423 ops/s     wave p50=   30.9us  p99=    49.2us
  valkey INCRBY     (1c, P=64, mem)                              1076259 ops/s     wave p50=   59.1us  p99=    80.9us
  rvisor CounterAdd (16c, P=1, mem)                               218872 ops/s     op p50=   47.8us  p99=   161.1us
  valkey INCRBY     (16c, P=1, mem)                               115271 ops/s     op p50=  134.7us  p99=   242.4us
  rvisor CounterAdd (16c, P=16, mem)                             2330007 ops/s     wave p50=   78.5us  p99=   220.6us
  valkey INCRBY     (16c, P=16, mem)                             1026348 ops/s     wave p50=  233.8us  p99=   443.8us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        7233 ops/s     op p50=  134.6us  p99=   168.2us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   7246 ops/s     op p50=  134.3us  p99=   160.6us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      52157 ops/s     op p50=  280.7us  p99=   496.5us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 55072 ops/s     op p50=  259.9us  p99=   499.1us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    544417 ops/s     wave p50=  376.2us  p99=   621.0us
  valkey INCRBY     (16c, P=16, appendfsync=always)               401701 ops/s     wave p50=  540.3us  p99=  1034.2us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             44111 ops/s     op p50=   22.5us  p99=    37.1us
  valkey Lua EVAL bound (1c, P=1, mem)                             33120 ops/s     op p50=   31.2us  p99=    49.1us
  rvisor BoundedCounter (16c, P=1, mem)                           217163 ops/s     op p50=   57.4us  p99=   147.1us
  valkey Lua EVAL bound (16c, P=1, mem)                            77274 ops/s     op p50=  195.5us  p99=   365.1us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   16220 cycles/s  cycle p50=   59.9us  p99=    82.3us
  rvisor Lock (1c, WAL buffered)                                   14151 cycles/s  cycle p50=   71.9us  p99=    92.7us
  rvisor Lock (1c, WAL fdatasync)                                   3327 cycles/s  cycle p50=  292.0us  p99=   418.0us
  valkey Lock (1c, appendonly=no)                                  12439 cycles/s  cycle p50=   81.3us  p99=   104.2us
  valkey Lock (1c, appendfsync=always)                              3186 cycles/s  cycle p50=  308.3us  p99=   352.1us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  70921 cycles/s  cycle p50=  207.7us  p99=   406.1us
  rvisor Lock (16c, WAL buffered)                                  66241 cycles/s  cycle p50=  226.9us  p99=   400.3us
  rvisor Lock (16c, WAL fdatasync)                                 22930 cycles/s  cycle p50=  650.6us  p99=  1018.8us
  valkey Lock (16c, appendonly=no)                                 33778 cycles/s  cycle p50=  463.0us  p99=   634.6us
  valkey Lock (16c, appendfsync=always)                            17476 cycles/s  cycle p50=  859.8us  p99=  1313.2us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2283681 msgs/s (  139.4 MiB/s)  batch p50=   26.7us  p99=    46.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 876168 msgs/s (   53.5 MiB/s)  batch p50=   70.7us  p99=   101.4us
  nats JS Memory pub  (bounded stream, pipelined)                 366004 msgs/s (   22.3 MiB/s)  batch p50=  150.0us  p99=   800.0us
  rvisor Ring append  (WAL buffered, durable=true)               1666274 msgs/s (  101.7 MiB/s)  batch p50=   36.8us  p99=    62.3us
  nats JS File pub    (default sync=2m, buffered)                 297769 msgs/s (   18.2 MiB/s)  batch p50=  205.6us  p99=   535.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               353349 msgs/s (   21.6 MiB/s)  batch p50=  178.7us  p99=   194.2us
  nats JS File pub    (sync_interval=always fsync)                  8622 msgs/s (    0.5 MiB/s)  batch p50= 7351.8us  p99=  7437.8us
  rvisor Ring fetch   (mem, durable=false)                       2487579 msgs/s (  151.8 MiB/s)  batch p50=   24.0us  p99=    41.7us
  nats JS Memory pull (ack_policy=none)                           462216 msgs/s (   28.2 MiB/s)  batch p50=  128.1us  p99=   513.1us
  rvisor Ring fetch   (WAL buffered)                             2261300 msgs/s (  138.0 MiB/s)  batch p50=   26.6us  p99=    43.2us
  nats JS File pull   (default sync=2m)                           409559 msgs/s (   25.0 MiB/s)  batch p50=  149.1us  p99=   217.5us
  rvisor Ring fetch   (WAL fdatasync)                            2477727 msgs/s (  151.2 MiB/s)  batch p50=   23.9us  p99=    34.1us
  nats JS File pull   (sync_interval=always)                      283500 msgs/s (   17.3 MiB/s)  batch p50=  184.5us  p99=   238.1us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5653465 msgs/s (  345.1 MiB/s)  batch p50=   36.3us  p99=    73.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                1560199 msgs/s (   95.2 MiB/s)  batch p50=  159.2us  p99=   206.3us
  nats JS Memory pub  (bounded stream, pipelined)                 482425 msgs/s (   29.4 MiB/s)  batch p50=  444.7us  p99=  1198.9us
  rvisor Ring append  (WAL buffered, durable=true)               4056768 msgs/s (  247.6 MiB/s)  batch p50=   53.2us  p99=   160.0us
  nats JS File pub    (default sync=2m, buffered)                 356683 msgs/s (   21.8 MiB/s)  batch p50=  677.6us  p99=  1231.8us
  rvisor Ring append  (WAL fdatasync, durable=true)              1096675 msgs/s (   66.9 MiB/s)  batch p50=  227.9us  p99=   267.1us
  nats JS File pub    (sync_interval=always fsync)                  8716 msgs/s (    0.5 MiB/s)  batch p50=29080.6us  p99= 29080.6us
  rvisor Ring fetch   (mem, durable=false)                       6246290 msgs/s (  381.2 MiB/s)  batch p50=   36.0us  p99=    57.1us
  nats JS Memory pull (ack_policy=none)                           646919 msgs/s (   39.5 MiB/s)  batch p50=  348.5us  p99=   909.1us
  rvisor Ring fetch   (WAL buffered)                             6184667 msgs/s (  377.5 MiB/s)  batch p50=   36.6us  p99=    57.3us
  nats JS File pull   (default sync=2m)                           564837 msgs/s (   34.5 MiB/s)  batch p50=  401.4us  p99=   787.0us
  rvisor Ring fetch   (WAL fdatasync)                            6114784 msgs/s (  373.2 MiB/s)  batch p50=   37.0us  p99=    59.1us
  nats JS File pull   (sync_interval=always)                      365175 msgs/s (   22.3 MiB/s)  batch p50=  463.0us  p99=   463.0us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       7254457 msgs/s (  442.8 MiB/s)  batch p50=   92.4us  p99=   475.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                1849438 msgs/s (  112.9 MiB/s)  batch p50=  526.6us  p99=   635.7us
  nats JS Memory pub  (bounded stream, pipelined)                 541531 msgs/s (   33.1 MiB/s)  batch p50= 1485.5us  p99=  2918.0us
  rvisor Ring append  (WAL buffered, durable=true)               7138625 msgs/s (  435.7 MiB/s)  batch p50=  129.7us  p99=   158.3us
  nats JS File pub    (default sync=2m, buffered)                 405174 msgs/s (   24.7 MiB/s)  batch p50= 2489.8us  p99=  3026.2us
  rvisor Ring append  (WAL fdatasync, durable=true)              2700788 msgs/s (  164.8 MiB/s)  batch p50=  360.4us  p99=   533.5us
  nats JS File pub    (sync_interval=always fsync)                  8688 msgs/s (    0.5 MiB/s)  batch p50=117859.9us  p99=117859.9us
  rvisor Ring fetch   (mem, durable=false)                       9843344 msgs/s (  600.8 MiB/s)  batch p50=   83.1us  p99=    99.6us
  nats JS Memory pull (ack_policy=none)                           811967 msgs/s (   49.6 MiB/s)  batch p50= 1132.9us  p99=  1237.2us
  rvisor Ring fetch   (WAL buffered)                             9981650 msgs/s (  609.2 MiB/s)  batch p50=   84.2us  p99=    96.3us
  nats JS File pull   (default sync=2m)                           629176 msgs/s (   38.4 MiB/s)  batch p50= 1430.4us  p99=  2034.8us
  rvisor Ring fetch   (WAL fdatasync)                           10197597 msgs/s (  622.4 MiB/s)  batch p50=   82.4us  p99=   108.4us
  nats JS File pull   (sync_interval=always)                      634323 msgs/s (   38.7 MiB/s)  batch p50= 1614.2us  p99=  1614.2us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1711915 msgs/s (  417.9 MiB/s)  batch p50=   34.8us  p99=    60.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                 850071 msgs/s (  207.5 MiB/s)  batch p50=   73.6us  p99=   103.5us
  nats JS Memory pub  (bounded stream, pipelined)                 329143 msgs/s (   80.4 MiB/s)  batch p50=  166.4us  p99=   740.0us
  rvisor Ring append  (WAL buffered, durable=true)               1268049 msgs/s (  309.6 MiB/s)  batch p50=   46.9us  p99=    74.3us
  nats JS File pub    (default sync=2m, buffered)                 277436 msgs/s (   67.7 MiB/s)  batch p50=  217.2us  p99=   510.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               290619 msgs/s (   71.0 MiB/s)  batch p50=  216.2us  p99=   240.3us
  nats JS File pub    (sync_interval=always fsync)                  8556 msgs/s (    2.1 MiB/s)  batch p50= 7360.4us  p99=  7517.4us
  rvisor Ring fetch   (mem, durable=false)                       2158538 msgs/s (  527.0 MiB/s)  batch p50=   27.6us  p99=    47.4us
  nats JS Memory pull (ack_policy=none)                           364634 msgs/s (   89.0 MiB/s)  batch p50=  164.3us  p99=   393.5us
  rvisor Ring fetch   (WAL buffered)                             2076912 msgs/s (  507.1 MiB/s)  batch p50=   28.2us  p99=    45.8us
  nats JS File pull   (default sync=2m)                           320736 msgs/s (   78.3 MiB/s)  batch p50=  180.4us  p99=   223.7us
  rvisor Ring fetch   (WAL fdatasync)                            2034630 msgs/s (  496.7 MiB/s)  batch p50=   28.6us  p99=    40.2us
  nats JS File pull   (sync_interval=always)                      238000 msgs/s (   58.1 MiB/s)  batch p50=  185.1us  p99=   210.6us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3200150 msgs/s (  781.3 MiB/s)  batch p50=   72.1us  p99=   247.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1314438 msgs/s (  320.9 MiB/s)  batch p50=  190.4us  p99=   248.1us
  nats JS Memory pub  (bounded stream, pipelined)                 446453 msgs/s (  109.0 MiB/s)  batch p50=  481.1us  p99=  1707.5us
  rvisor Ring append  (WAL buffered, durable=true)               1983958 msgs/s (  484.4 MiB/s)  batch p50=  120.5us  p99=   333.4us
  nats JS File pub    (default sync=2m, buffered)                 329461 msgs/s (   80.4 MiB/s)  batch p50=  727.7us  p99=  1351.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               789931 msgs/s (  192.9 MiB/s)  batch p50=  318.0us  p99=   352.1us
  nats JS File pub    (sync_interval=always fsync)                  8422 msgs/s (    2.1 MiB/s)  batch p50=30221.1us  p99= 30221.1us
  rvisor Ring fetch   (mem, durable=false)                       4445209 msgs/s ( 1085.3 MiB/s)  batch p50=   50.1us  p99=    75.3us
  nats JS Memory pull (ack_policy=none)                           569819 msgs/s (  139.1 MiB/s)  batch p50=  388.1us  p99=  1483.4us
  rvisor Ring fetch   (WAL buffered)                             4403488 msgs/s ( 1075.1 MiB/s)  batch p50=   50.7us  p99=    70.7us
  nats JS File pull   (default sync=2m)                           472443 msgs/s (  115.3 MiB/s)  batch p50=  452.0us  p99=   879.3us
  rvisor Ring fetch   (WAL fdatasync)                            4305809 msgs/s ( 1051.2 MiB/s)  batch p50=   51.2us  p99=    69.8us
  nats JS File pull   (sync_interval=always)                      324466 msgs/s (   79.2 MiB/s)  batch p50=  447.0us  p99=   447.0us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4460098 msgs/s ( 1088.9 MiB/s)  batch p50=  200.5us  p99=   541.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                1529212 msgs/s (  373.3 MiB/s)  batch p50=  656.2us  p99=   782.8us
  nats JS Memory pub  (bounded stream, pipelined)                 490383 msgs/s (  119.7 MiB/s)  batch p50= 1660.7us  p99=  3106.0us
  rvisor Ring append  (WAL buffered, durable=true)               2681090 msgs/s (  654.6 MiB/s)  batch p50=  315.2us  p99=   570.6us
  nats JS File pub    (default sync=2m, buffered)                 356637 msgs/s (   87.1 MiB/s)  batch p50= 2871.4us  p99=  3301.4us
  rvisor Ring append  (WAL fdatasync, durable=true)              1424627 msgs/s (  347.8 MiB/s)  batch p50=  696.4us  p99=  1044.2us
  nats JS File pub    (sync_interval=always fsync)                  8655 msgs/s (    2.1 MiB/s)  batch p50=118307.5us  p99=118307.5us
  rvisor Ring fetch   (mem, durable=false)                       6288917 msgs/s ( 1535.4 MiB/s)  batch p50=  124.2us  p99=   143.6us
  nats JS Memory pull (ack_policy=none)                           747092 msgs/s (  182.4 MiB/s)  batch p50= 1282.5us  p99=  1480.8us
  rvisor Ring fetch   (WAL buffered)                             6302227 msgs/s ( 1538.6 MiB/s)  batch p50=  123.7us  p99=   149.6us
  nats JS File pull   (default sync=2m)                           547789 msgs/s (  133.7 MiB/s)  batch p50= 1592.4us  p99=  1949.4us
  rvisor Ring fetch   (WAL fdatasync)                            6004414 msgs/s ( 1465.9 MiB/s)  batch p50=  139.7us  p99=   206.1us
  nats JS File pull   (sync_interval=always)                      401183 msgs/s (   97.9 MiB/s)  batch p50= 2552.3us  p99=  2552.3us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        959299 msgs/s (  936.8 MiB/s)  batch p50=   63.5us  p99=   124.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 711191 msgs/s (  694.5 MiB/s)  batch p50=   88.8us  p99=   118.7us
  nats JS Memory pub  (bounded stream, pipelined)                 252732 msgs/s (  246.8 MiB/s)  batch p50=  216.4us  p99=  1060.8us
  rvisor Ring append  (WAL buffered, durable=true)                534614 msgs/s (  522.1 MiB/s)  batch p50=  116.3us  p99=   178.1us
  nats JS File pub    (default sync=2m, buffered)                 211777 msgs/s (  206.8 MiB/s)  batch p50=  277.4us  p99=   871.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               201735 msgs/s (  197.0 MiB/s)  batch p50=  314.1us  p99=   333.4us
  nats JS File pub    (sync_interval=always fsync)                  7862 msgs/s (    7.7 MiB/s)  batch p50= 8157.9us  p99=  8262.2us
  rvisor Ring fetch   (mem, durable=false)                       1358662 msgs/s ( 1326.8 MiB/s)  batch p50=   44.2us  p99=    67.3us
  nats JS Memory pull (ack_policy=none)                           286590 msgs/s (  279.9 MiB/s)  batch p50=  209.2us  p99=   613.6us
  rvisor Ring fetch   (WAL buffered)                             1373672 msgs/s ( 1341.5 MiB/s)  batch p50=   43.5us  p99=    69.0us
  nats JS File pull   (default sync=2m)                           250029 msgs/s (  244.2 MiB/s)  batch p50=  216.4us  p99=   559.0us
  rvisor Ring fetch   (WAL fdatasync)                            1310287 msgs/s ( 1279.6 MiB/s)  batch p50=   43.9us  p99=    63.6us
  nats JS File pull   (sync_interval=always)                      145073 msgs/s (  141.7 MiB/s)  batch p50=  261.8us  p99=   274.1us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1391733 msgs/s ( 1359.1 MiB/s)  batch p50=  174.1us  p99=   375.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1057336 msgs/s ( 1032.6 MiB/s)  batch p50=  238.7us  p99=   276.7us
  nats JS Memory pub  (bounded stream, pipelined)                 322689 msgs/s (  315.1 MiB/s)  batch p50=  716.4us  p99=  1578.6us
  rvisor Ring append  (WAL buffered, durable=true)                697332 msgs/s (  681.0 MiB/s)  batch p50=  360.9us  p99=   547.2us
  nats JS File pub    (default sync=2m, buffered)                 271730 msgs/s (  265.4 MiB/s)  batch p50=  815.5us  p99=  1697.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               393567 msgs/s (  384.3 MiB/s)  batch p50=  653.3us  p99=   741.6us
  nats JS File pub    (sync_interval=always fsync)                  8087 msgs/s (    7.9 MiB/s)  batch p50=31646.0us  p99= 31646.0us
  rvisor Ring fetch   (mem, durable=false)                       1956642 msgs/s ( 1910.8 MiB/s)  batch p50=  117.1us  p99=   184.7us
  nats JS Memory pull (ack_policy=none)                           457188 msgs/s (  446.5 MiB/s)  batch p50=  495.2us  p99=  1704.3us
  rvisor Ring fetch   (WAL buffered)                             1886156 msgs/s ( 1841.9 MiB/s)  batch p50=  122.5us  p99=   191.6us
  nats JS File pull   (default sync=2m)                           367108 msgs/s (  358.5 MiB/s)  batch p50=  519.7us  p99=  2784.7us
  rvisor Ring fetch   (WAL fdatasync)                            2225675 msgs/s ( 2173.5 MiB/s)  batch p50=   98.8us  p99=   118.0us
  nats JS File pull   (sync_interval=always)                      259913 msgs/s (  253.8 MiB/s)  batch p50=  580.2us  p99=   580.2us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1424788 msgs/s ( 1391.4 MiB/s)  batch p50=  658.0us  p99=   826.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1241954 msgs/s ( 1212.8 MiB/s)  batch p50=  793.2us  p99=  1041.8us
  nats JS Memory pub  (bounded stream, pipelined)                 376953 msgs/s (  368.1 MiB/s)  batch p50= 2361.5us  p99=  4128.6us
  rvisor Ring append  (WAL buffered, durable=true)                709379 msgs/s (  692.8 MiB/s)  batch p50= 1401.9us  p99=  1568.9us
  nats JS File pub    (default sync=2m, buffered)                 302907 msgs/s (  295.8 MiB/s)  batch p50= 3318.4us  p99=  3858.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               497284 msgs/s (  485.6 MiB/s)  batch p50= 2026.1us  p99=  2363.9us
  nats JS File pub    (sync_interval=always fsync)                  8068 msgs/s (    7.9 MiB/s)  batch p50=126925.4us  p99=126925.4us
  rvisor Ring fetch   (mem, durable=false)                       1995111 msgs/s ( 1948.4 MiB/s)  batch p50=  408.1us  p99=   618.2us
  nats JS Memory pull (ack_policy=none)                           591860 msgs/s (  578.0 MiB/s)  batch p50= 1582.7us  p99=  2029.6us
  rvisor Ring fetch   (WAL buffered)                             1826592 msgs/s ( 1783.8 MiB/s)  batch p50=  452.7us  p99=   600.8us
  nats JS File pull   (default sync=2m)                           424308 msgs/s (  414.4 MiB/s)  batch p50= 1827.5us  p99=  3935.0us
  rvisor Ring fetch   (WAL fdatasync)                            1903500 msgs/s ( 1858.9 MiB/s)  batch p50=  469.8us  p99=   600.6us
  nats JS File pull   (sync_interval=always)                      323147 msgs/s (  315.6 MiB/s)  batch p50= 3168.6us  p99=  3168.6us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        415998 msgs/s ( 1625.0 MiB/s)  batch p50=  149.5us  p99=   183.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                 396350 msgs/s ( 1548.2 MiB/s)  batch p50=  158.7us  p99=   241.9us
  nats JS Memory pub  (bounded stream, pipelined)                 137591 msgs/s (  537.5 MiB/s)  batch p50=  409.5us  p99=  1061.7us
  rvisor Ring append  (WAL buffered, durable=true)                189247 msgs/s (  739.2 MiB/s)  batch p50=  331.9us  p99=   397.4us
  nats JS File pub    (default sync=2m, buffered)                 118427 msgs/s (  462.6 MiB/s)  batch p50=  453.1us  p99=  1187.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                99241 msgs/s (  387.7 MiB/s)  batch p50=  641.1us  p99=   673.6us
  nats JS File pub    (sync_interval=always fsync)                  6510 msgs/s (   25.4 MiB/s)  batch p50= 9730.9us  p99=  9927.3us
  rvisor Ring fetch   (mem, durable=false)                        666450 msgs/s ( 2603.3 MiB/s)  batch p50=   89.8us  p99=   125.1us
  nats JS Memory pull (ack_policy=none)                           187218 msgs/s (  731.3 MiB/s)  batch p50=  335.1us  p99=   420.9us
  rvisor Ring fetch   (WAL buffered)                              681028 msgs/s ( 2660.3 MiB/s)  batch p50=   88.7us  p99=   113.6us
  nats JS File pull   (default sync=2m)                           158905 msgs/s (  620.7 MiB/s)  batch p50=  293.0us  p99=  1778.1us
  rvisor Ring fetch   (WAL fdatasync)                             644381 msgs/s ( 2517.1 MiB/s)  batch p50=   88.6us  p99=   118.1us
  nats JS File pull   (sync_interval=always)                      116687 msgs/s (  455.8 MiB/s)  batch p50=  333.8us  p99=   398.8us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        423460 msgs/s ( 1654.1 MiB/s)  batch p50=  593.1us  p99=   702.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                 512945 msgs/s ( 2003.7 MiB/s)  batch p50=  478.7us  p99=   655.7us
  nats JS Memory pub  (bounded stream, pipelined)                 182405 msgs/s (  712.5 MiB/s)  batch p50= 1283.8us  p99=  2426.3us
  rvisor Ring append  (WAL buffered, durable=true)                187846 msgs/s (  733.8 MiB/s)  batch p50= 1354.0us  p99=  1414.6us
  nats JS File pub    (default sync=2m, buffered)                 169435 msgs/s (  661.9 MiB/s)  batch p50= 1411.5us  p99=  2102.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               128120 msgs/s (  500.5 MiB/s)  batch p50= 1992.0us  p99=  2081.5us
  nats JS File pub    (sync_interval=always fsync)                  6528 msgs/s (   25.5 MiB/s)  batch p50=39155.2us  p99= 39155.2us
  rvisor Ring fetch   (mem, durable=false)                        611315 msgs/s ( 2388.0 MiB/s)  batch p50=  376.7us  p99=   522.7us
  nats JS Memory pull (ack_policy=none)                           258101 msgs/s ( 1008.2 MiB/s)  batch p50= 1059.7us  p99=  1147.9us
  rvisor Ring fetch   (WAL buffered)                              525193 msgs/s ( 2051.5 MiB/s)  batch p50=  444.5us  p99=   562.6us
  nats JS File pull   (default sync=2m)                           213416 msgs/s (  833.7 MiB/s)  batch p50=  747.7us  p99=  2174.5us
  rvisor Ring fetch   (WAL fdatasync)                             498951 msgs/s ( 1949.0 MiB/s)  batch p50=  467.9us  p99=   614.1us
  nats JS File pull   (sync_interval=always)                      129285 msgs/s (  505.0 MiB/s)  batch p50= 1666.5us  p99=  1666.5us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        419908 msgs/s ( 1640.3 MiB/s)  batch p50= 2424.8us  p99=  2471.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 552026 msgs/s ( 2156.4 MiB/s)  batch p50= 1752.5us  p99=  1870.3us
  nats JS Memory pub  (bounded stream, pipelined)                 196774 msgs/s (  768.6 MiB/s)  batch p50= 5264.7us  p99=  5579.3us
  rvisor Ring append  (WAL buffered, durable=true)                185552 msgs/s (  724.8 MiB/s)  batch p50= 5496.6us  p99=  5573.4us
  nats JS File pub    (default sync=2m, buffered)                 199412 msgs/s (  779.0 MiB/s)  batch p50= 4830.2us  p99=  5993.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               130505 msgs/s (  509.8 MiB/s)  batch p50= 7856.8us  p99=  7979.7us
  nats JS File pub    (sync_interval=always fsync)                  6494 msgs/s (   25.4 MiB/s)  batch p50=157679.5us  p99=157679.5us
  rvisor Ring fetch   (mem, durable=false)                        525768 msgs/s ( 2053.8 MiB/s)  batch p50= 1416.0us  p99=  1736.5us
  nats JS Memory pull (ack_policy=none)                           278827 msgs/s ( 1089.2 MiB/s)  batch p50= 3636.3us  p99=  4091.4us
  rvisor Ring fetch   (WAL buffered)                              480635 msgs/s ( 1877.5 MiB/s)  batch p50= 1454.9us  p99=  1821.6us
  nats JS File pull   (default sync=2m)                           225072 msgs/s (  879.2 MiB/s)  batch p50= 4296.6us  p99=  4966.5us
  rvisor Ring fetch   (WAL fdatasync)                             634570 msgs/s ( 2478.8 MiB/s)  batch p50= 1425.1us  p99=  1822.4us
  nats JS File pull   (sync_interval=always)                      132440 msgs/s (  517.3 MiB/s)  batch p50= 7731.5us  p99=  7731.5us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                13113801 msgs/s (  800.4 MiB/s)  wave p50=  577.0us  p99=  1324.8us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                1954213 msgs/s ( 1908.4 MiB/s)  wave p50=  763.8us  p99=  1603.6us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   962063 msgs/s | put=  2393159 (p50=  25.8us) | consume=  1608816 (p50=  25.5us, p99=   40.5us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   683827 msgs/s | put=  2673799 (p50=  22.9us) | consume=   918814 (p50=  52.4us, p99=   72.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   213738 msgs/s | put=   389938 (p50= 150.6us) | consume=   473013 (p50= 124.9us, p99=  195.1us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   121181 msgs/s | put=   335149 (p50= 157.4us) | consume=   189813 (p50= 314.1us, p99=  914.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   855546 msgs/s | put=  2653170 (p50=  23.0us) | consume=  1262727 (p50= 135.8us, p99= 3737.6us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   119990 msgs/s | put=   349942 (p50= 157.1us) | consume=   182602 (p50=1266.2us, p99= 2902.2us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2075911 msgs/s | put=  7629795 (p50=  31.8us) | consume=  2851838 (p50=  43.1us, p99=   59.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1452950 msgs/s | put=  7811070 (p50=  31.4us) | consume=  1784976 (p50=  94.7us, p99=  116.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   266781 msgs/s | put=   426092 (p50= 498.9us) | consume=   713532 (p50= 334.4us, p99=  393.4us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   160366 msgs/s | put=   439922 (p50= 468.1us) | consume=   252360 (p50= 919.5us, p99= 2013.6us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1526614 msgs/s | put=  7275724 (p50=  33.0us) | consume=  1931989 (p50= 367.8us, p99= 2952.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   131465 msgs/s | put=   437907 (p50= 468.3us) | consume=   187864 (p50=5016.0us, p99= 9094.6us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   496527 msgs/s | put=  1432116 (p50=  42.9us) | consume=   760040 (p50=  49.0us, p99=   64.8us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   407459 msgs/s | put=  1476994 (p50=  41.7us) | consume=   562687 (p50=  77.2us, p99=  105.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   121624 msgs/s | put=   213209 (p50= 256.4us) | consume=   283142 (p50= 211.6us, p99=  536.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    89364 msgs/s | put=   241476 (p50= 224.6us) | consume=   141864 (p50= 396.3us, p99= 1437.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   512644 msgs/s | put=  1443890 (p50=  42.5us) | consume=   794850 (p50= 181.0us, p99= 4361.5us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    95149 msgs/s | put=   212669 (p50= 248.8us) | consume=   172185 (p50=1466.6us, p99= 2736.6us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   956739 msgs/s | put=  3049240 (p50=  79.3us) | consume=  1394183 (p50= 114.7us, p99=  147.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   836757 msgs/s | put=  2407694 (p50= 103.8us) | consume=  1282453 (p50= 149.4us, p99=  209.3us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   178539 msgs/s | put=   281599 (p50= 716.4us) | consume=   487836 (p50= 493.3us, p99=  788.3us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   123451 msgs/s | put=   281915 (p50= 727.9us) | consume=   219625 (p50=1050.0us, p99= 2101.2us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   909414 msgs/s | put=  3083831 (p50=  79.3us) | consume=  1289762 (p50= 495.9us, p99= 2814.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   104517 msgs/s | put=   290451 (p50= 804.0us) | consume=   163268 (p50=6251.1us, p99= 8046.5us)
ok
test bench_5_durable_writes ... 
=== [5] Durable writes: rvisor WAL buffered and fdatasync vs Valkey appendfsync=always ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          46999 ops/s     op p50=   20.6us  p99=    37.0us
  CounterAdd 1c P=1   rvisor WAL fdatasync                          7309 ops/s     op p50=  133.9us  p99=   174.4us
  INCRBY     1c P=1   valkey appendfsync=always                     7072 ops/s     op p50=  141.1us  p99=   172.0us
  CounterAdd 1c P=16  rvisor WAL buffered                         522964 ops/s     wave p50=   29.9us  p99=    45.3us
  CounterAdd 1c P=16  rvisor WAL fdatasync                        109709 ops/s     wave p50=  144.0us  p99=   185.5us
  INCRBY     1c P=16  valkey appendfsync=always                   100193 ops/s     wave p50=  152.8us  p99=   206.5us
  DictPut    1c P=1   rvisor WAL buffered                          45909 ops/s     op p50=   21.1us  p99=    36.4us
  DictPut    1c P=1   rvisor WAL fdatasync                          7127 ops/s     op p50=  138.1us  p99=   183.1us
  SET        1c P=1   valkey appendfsync=always                     7274 ops/s     op p50=  133.8us  p99=   178.5us
  DictPut    1c B=64  rvisor WAL buffered                        1551734 keys/s    batch p50=   40.0us  p99=    61.3us
  DictPut    1c B=64  rvisor WAL fdatasync                        318206 keys/s    batch p50=  199.7us  p99=   228.6us
  MSET       1c B=64  valkey appendfsync=always                   306290 keys/s    batch p50=  206.8us  p99=   235.8us
  Lock       1c       rvisor WAL buffered                          15763 cyc/s     cycle p50=   61.8us  p99=    83.3us
  Lock       1c       rvisor WAL fdatasync                          3453 cyc/s     cycle p50=  286.8us  p99=   346.4us
  Lock       1c       valkey appendfsync=always                     3197 cyc/s     cycle p50=  308.0us  p99=   364.6us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        185683 ops/s     op p50=   74.5us  p99=   189.6us
  CounterAdd 16c P=1   rvisor WAL fdatasync                        52532 ops/s     op p50=  292.7us  p99=   539.6us
  INCRBY     16c P=1   valkey appendfsync=always                   55903 ops/s     op p50=  262.3us  p99=   504.2us
  CounterAdd 16c P=16  rvisor WAL buffered                       1649176 ops/s     wave p50=  110.9us  p99=   560.4us
  CounterAdd 16c P=16  rvisor WAL fdatasync                       635724 ops/s     wave p50=  358.0us  p99=   675.3us
  INCRBY     16c P=16  valkey appendfsync=always                  469351 ops/s     wave p50=  489.4us  p99=   948.6us
  DictPut    16c P=1   rvisor WAL buffered                        159257 ops/s     op p50=   82.3us  p99=   299.3us
  DictPut    16c P=1   rvisor WAL fdatasync                        49227 ops/s     op p50=  315.1us  p99=   578.1us
  SET        16c P=1   valkey appendfsync=always                   52628 ops/s     op p50=  282.3us  p99=   548.4us
  DictPut    16c B=64  rvisor WAL buffered                       2163509 keys/s    batch p50=  464.9us  p99=  1837.4us
  DictPut    16c B=64  rvisor WAL fdatasync                      1177953 keys/s    batch p50=  875.5us  p99=  1129.5us
  MSET       16c B=64  valkey appendfsync=always                 1412002 keys/s    batch p50=  647.3us  p99=  1266.9us
  Lock       16c       rvisor WAL buffered                         62342 cyc/s     cycle p50=  210.4us  p99=   483.1us
  Lock       16c       rvisor WAL fdatasync                        21897 cyc/s     cycle p50=  675.8us  p99=  1082.1us
  Lock       16c       valkey appendfsync=always                   17066 cyc/s     cycle p50=  886.7us  p99=  1341.3us
ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 21.03s

step=comparator-2 exit=0
```

#### Trial 3, raw

```text
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/763dcfa6cc19c331/out/comparator_bench-763dcfa6cc19c331)

running 5 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              44694 ops/s     op p50=   23.0us  p99=    35.8us
  valkey SET      (64B, 1c, P=1, mem)                              43042 ops/s     op p50=   21.3us  p99=    38.3us
  rvisor DictGet  (64B, 1c, P=1, mem)                              43169 ops/s     op p50=   22.9us  p99=    37.8us
  valkey GET      (64B, 1c, P=1, mem)                              45585 ops/s     op p50=   21.3us  p99=    38.5us
  rvisor DictPut  (64B, 1c, P=64, mem)                           1352661 ops/s     wave p50=   46.2us  p99=    67.9us
  valkey SET      (64B, 1c, P=64, mem)                           1040582 ops/s     wave p50=   60.8us  p99=    83.4us
  rvisor DictGet  (64B, 1c, P=64, mem)                           1605504 ops/s     wave p50=   38.9us  p99=    59.1us
  valkey GET      (64B, 1c, P=64, mem)                           1166870 ops/s     wave p50=   53.8us  p99=    75.6us
  rvisor DictPut  (64B, 16c, P=1, mem)                            219572 ops/s     op p50=   62.1us  p99=   154.1us
  valkey SET      (64B, 16c, P=1, mem)                            112698 ops/s     op p50=  137.4us  p99=   251.0us
  rvisor DictGet  (64B, 16c, P=1, mem)                            214188 ops/s     op p50=   58.0us  p99=   151.7us
  valkey GET      (64B, 16c, P=1, mem)                            114249 ops/s     op p50=  135.8us  p99=   243.5us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1596465 ops/s     wave p50=  129.4us  p99=   383.7us
  valkey SET      (64B, 16c, P=16, mem)                           931839 ops/s     wave p50=  255.1us  p99=   485.0us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2273827 ops/s     wave p50=   90.7us  p99=   263.4us
  valkey GET      (64B, 16c, P=16, mem)                          1053107 ops/s     wave p50=  226.7us  p99=   424.3us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            41989 ops/s     op p50=   23.3us  p99=    37.4us
  valkey SET      (1024B, 1c, P=1, mem)                            44392 ops/s     op p50=   21.7us  p99=    39.8us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            46125 ops/s     op p50=   20.6us  p99=    36.8us
  valkey GET      (1024B, 1c, P=1, mem)                            41352 ops/s     op p50=   24.8us  p99=    40.3us
  rvisor DictPut  (1024B, 1c, P=64, mem)                         1034290 ops/s     wave p50=   60.1us  p99=    84.0us
  valkey SET      (1024B, 1c, P=64, mem)                          608922 ops/s     wave p50=  109.9us  p99=   134.4us
  rvisor DictGet  (1024B, 1c, P=64, mem)                         1231610 ops/s     wave p50=   50.4us  p99=    73.3us
  valkey GET      (1024B, 1c, P=64, mem)                          955766 ops/s     wave p50=   65.2us  p99=    89.6us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          196255 ops/s     op p50=   63.1us  p99=   160.8us
  valkey SET      (1024B, 16c, P=1, mem)                          109343 ops/s     op p50=  140.9us  p99=   258.8us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          213197 ops/s     op p50=   56.2us  p99=   155.3us
  valkey GET      (1024B, 16c, P=1, mem)                          110053 ops/s     op p50=  141.1us  p99=   253.8us
  rvisor DictPut  (1024B, 16c, P=16, mem)                        1366286 ops/s     wave p50=  151.0us  p99=   416.1us
  valkey SET      (1024B, 16c, P=16, mem)                         805172 ops/s     wave p50=  292.1us  p99=   557.7us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        1778639 ops/s     wave p50=  108.0us  p99=   286.1us
  valkey GET      (1024B, 16c, P=16, mem)                         810274 ops/s     wave p50=  299.9us  p99=   559.1us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                           1848848 keys/s    batch p50=   33.9us  p99=    50.5us
  valkey MSET     (64B, 1c, B=64, mem)                           1564019 keys/s    batch p50=   40.0us  p99=    60.3us
  rvisor DictGet  (64B, 1c, B=64, mem)                           2144481 keys/s    batch p50=   28.6us  p99=    46.3us
  valkey MGET     (64B, 1c, B=64, mem)                           1736416 keys/s    batch p50=   36.3us  p99=    52.0us
  rvisor DictPut  (64B, 16c, B=64, mem)                          3116659 keys/s    batch p50=  298.9us  p99=  1287.9us
  valkey MSET     (64B, 16c, B=64, mem)                          3044368 keys/s    batch p50=  307.3us  p99=   593.8us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8224854 keys/s    batch p50=   60.8us  p99=   356.6us
  valkey MGET     (64B, 16c, B=64, mem)                          3744314 keys/s    batch p50=  255.1us  p99=   429.1us
  rvisor DictPut  (1024B, 1c, B=64, mem)                         1181721 keys/s    batch p50=   52.9us  p99=    75.0us
  valkey MSET     (1024B, 1c, B=64, mem)                         1114399 keys/s    batch p50=   55.5us  p99=    79.7us
  rvisor DictGet  (1024B, 1c, B=64, mem)                         1324826 keys/s    batch p50=   47.1us  p99=    65.6us
  valkey MGET     (1024B, 1c, B=64, mem)                         1323189 keys/s    batch p50=   46.8us  p99=    70.4us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2061645 keys/s    batch p50=  419.5us  p99=  1952.8us
  valkey MSET     (1024B, 16c, B=64, mem)                        1531749 keys/s    batch p50=  670.6us  p99=   723.6us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        3158384 keys/s    batch p50=  254.2us  p99=   679.5us
  valkey MGET     (1024B, 16c, B=64, mem)                        1844447 keys/s    batch p50=  538.8us  p99=   786.3us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    43325 ops/s     op p50=   23.2us  p99=    36.7us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     43647 ops/s     op p50=   21.1us  p99=    39.0us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                     7144 ops/s     op p50=  135.4us  p99=   183.6us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    45374 ops/s     op p50=   21.2us  p99=    38.3us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                7074 ops/s     op p50=  138.1us  p99=   183.1us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  196676 ops/s     op p50=   61.0us  p99=   161.1us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                   155144 ops/s     op p50=   92.7us  p99=   295.4us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                   47522 ops/s     op p50=  318.8us  p99=   565.0us
  valkey SET      (64B, 16c, P=1, appendonly=no)                  113295 ops/s     op p50=  136.7us  p99=   251.0us
  valkey SET      (64B, 16c, P=1, appendfsync=always)              49654 ops/s     op p50=  290.2us  p99=   565.7us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                1231373 keys/s    batch p50=  816.4us  p99=  1208.4us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)           1375862 keys/s    batch p50=  646.2us  p99=  1260.9us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 50682 ops/s     op p50=   19.3us  p99=    34.0us
  valkey INCRBY     (1c, P=1, mem)                                 38807 ops/s     op p50=   25.3us  p99=    40.8us
  rvisor CounterAdd (1c, P=64, mem)                              2042928 ops/s     wave p50=   30.3us  p99=    48.8us
  valkey INCRBY     (1c, P=64, mem)                              1174856 ops/s     wave p50=   54.4us  p99=    74.4us
  rvisor CounterAdd (16c, P=1, mem)                               212306 ops/s     op p50=   48.4us  p99=   177.9us
  valkey INCRBY     (16c, P=1, mem)                               115983 ops/s     op p50=  133.7us  p99=   242.6us
  rvisor CounterAdd (16c, P=16, mem)                             2542906 ops/s     wave p50=   62.5us  p99=   243.1us
  valkey INCRBY     (16c, P=16, mem)                             1090552 ops/s     wave p50=  219.2us  p99=   416.6us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                        7462 ops/s     op p50=  131.1us  p99=   166.3us
  valkey INCRBY     (1c, P=1, appendfsync=always)                   6940 ops/s     op p50=  143.1us  p99=   169.2us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                      54248 ops/s     op p50=  277.2us  p99=   504.8us
  valkey INCRBY     (16c, P=1, appendfsync=always)                 55014 ops/s     op p50=  264.6us  p99=   493.5us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                    507511 ops/s     wave p50=  384.9us  p99=   659.0us
  valkey INCRBY     (16c, P=16, appendfsync=always)               413043 ops/s     wave p50=  534.6us  p99=   958.3us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             50464 ops/s     op p50=   19.3us  p99=    34.9us
  valkey Lua EVAL bound (1c, P=1, mem)                             36258 ops/s     op p50=   26.2us  p99=    43.6us
  rvisor BoundedCounter (16c, P=1, mem)                           210492 ops/s     op p50=   55.7us  p99=   154.3us
  valkey Lua EVAL bound (16c, P=1, mem)                            78315 ops/s     op p50=  193.7us  p99=   358.0us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                   15181 cycles/s  cycle p50=   63.9us  p99=    87.3us
  rvisor Lock (1c, WAL buffered)                                   14738 cycles/s  cycle p50=   65.4us  p99=    91.5us
  rvisor Lock (1c, WAL fdatasync)                                   3242 cycles/s  cycle p50=  303.4us  p99=   337.7us
  valkey Lock (1c, appendonly=no)                                  14234 cycles/s  cycle p50=   67.8us  p99=    91.6us
  valkey Lock (1c, appendfsync=always)                              3144 cycles/s  cycle p50=  312.1us  p99=   340.2us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  70964 cycles/s  cycle p50=  202.6us  p99=   407.9us
  rvisor Lock (16c, WAL buffered)                                  66502 cycles/s  cycle p50=  229.7us  p99=   375.0us
  rvisor Lock (16c, WAL fdatasync)                                 22922 cycles/s  cycle p50=  638.1us  p99=  1028.8us
  valkey Lock (16c, appendonly=no)                                 33902 cycles/s  cycle p50=  461.8us  p99=   635.3us
  valkey Lock (16c, appendfsync=always)                            17143 cycles/s  cycle p50=  874.1us  p99=  1350.9us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                       2228704 msgs/s (  136.0 MiB/s)  batch p50=   27.5us  p99=    47.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 897165 msgs/s (   54.8 MiB/s)  batch p50=   68.5us  p99=    99.5us
  nats JS Memory pub  (bounded stream, pipelined)                 382871 msgs/s (   23.4 MiB/s)  batch p50=  146.1us  p99=   646.1us
  rvisor Ring append  (WAL buffered, durable=true)               1882432 msgs/s (  114.9 MiB/s)  batch p50=   31.8us  p99=    58.7us
  nats JS File pub    (default sync=2m, buffered)                 298558 msgs/s (   18.2 MiB/s)  batch p50=  202.5us  p99=   472.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               329616 msgs/s (   20.1 MiB/s)  batch p50=  190.8us  p99=   218.5us
  nats JS File pub    (sync_interval=always fsync)                  8672 msgs/s (    0.5 MiB/s)  batch p50= 7262.3us  p99=  7513.5us
  rvisor Ring fetch   (mem, durable=false)                       2500753 msgs/s (  152.6 MiB/s)  batch p50=   23.8us  p99=    37.3us
  nats JS Memory pull (ack_policy=none)                           490019 msgs/s (   29.9 MiB/s)  batch p50=  123.2us  p99=   244.6us
  rvisor Ring fetch   (WAL buffered)                             2423247 msgs/s (  147.9 MiB/s)  batch p50=   25.3us  p99=    40.5us
  nats JS File pull   (default sync=2m)                           400869 msgs/s (   24.5 MiB/s)  batch p50=  149.2us  p99=   202.7us
  rvisor Ring fetch   (WAL fdatasync)                            2220008 msgs/s (  135.5 MiB/s)  batch p50=   26.6us  p99=    38.6us
  nats JS File pull   (sync_interval=always)                      326279 msgs/s (   19.9 MiB/s)  batch p50=  161.0us  p99=   172.7us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       5738629 msgs/s (  350.3 MiB/s)  batch p50=   36.0us  p99=    74.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                1750793 msgs/s (  106.9 MiB/s)  batch p50=  140.7us  p99=   234.5us
  nats JS Memory pub  (bounded stream, pipelined)                 507617 msgs/s (   31.0 MiB/s)  batch p50=  410.5us  p99=  1447.4us
  rvisor Ring append  (WAL buffered, durable=true)               4083603 msgs/s (  249.2 MiB/s)  batch p50=   54.0us  p99=   138.9us
  nats JS File pub    (default sync=2m, buffered)                 386677 msgs/s (   23.6 MiB/s)  batch p50=  614.8us  p99=  1076.7us
  rvisor Ring append  (WAL fdatasync, durable=true)              1135596 msgs/s (   69.3 MiB/s)  batch p50=  218.2us  p99=   269.4us
  nats JS File pub    (sync_interval=always fsync)                  8527 msgs/s (    0.5 MiB/s)  batch p50=29717.4us  p99= 29717.4us
  rvisor Ring fetch   (mem, durable=false)                       6509117 msgs/s (  397.3 MiB/s)  batch p50=   35.0us  p99=    56.3us
  nats JS Memory pull (ack_policy=none)                           676886 msgs/s (   41.3 MiB/s)  batch p50=  335.5us  p99=  1652.7us
  rvisor Ring fetch   (WAL buffered)                             6320132 msgs/s (  385.8 MiB/s)  batch p50=   36.0us  p99=    55.0us
  nats JS File pull   (default sync=2m)                           568932 msgs/s (   34.7 MiB/s)  batch p50=  401.3us  p99=   898.4us
  rvisor Ring fetch   (WAL fdatasync)                            6364923 msgs/s (  388.5 MiB/s)  batch p50=   35.6us  p99=    50.0us
  nats JS File pull   (sync_interval=always)                      492553 msgs/s (   30.1 MiB/s)  batch p50=  440.8us  p99=   440.8us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       7090523 msgs/s (  432.8 MiB/s)  batch p50=   96.0us  p99=   468.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1898418 msgs/s (  115.9 MiB/s)  batch p50=  530.1us  p99=   663.3us
  nats JS Memory pub  (bounded stream, pipelined)                 548256 msgs/s (   33.5 MiB/s)  batch p50= 1598.6us  p99=  2549.0us
  rvisor Ring append  (WAL buffered, durable=true)               7289998 msgs/s (  444.9 MiB/s)  batch p50=  128.7us  p99=   152.9us
  nats JS File pub    (default sync=2m, buffered)                 405053 msgs/s (   24.7 MiB/s)  batch p50= 2422.9us  p99=  3259.3us
  rvisor Ring append  (WAL fdatasync, durable=true)              2683008 msgs/s (  163.8 MiB/s)  batch p50=  360.6us  p99=   544.3us
  nats JS File pub    (sync_interval=always fsync)                  8811 msgs/s (    0.5 MiB/s)  batch p50=116211.8us  p99=116211.8us
  rvisor Ring fetch   (mem, durable=false)                       9529354 msgs/s (  581.6 MiB/s)  batch p50=   84.9us  p99=   106.7us
  nats JS Memory pull (ack_policy=none)                           778353 msgs/s (   47.5 MiB/s)  batch p50= 1154.0us  p99=  2416.9us
  rvisor Ring fetch   (WAL buffered)                            10087912 msgs/s (  615.7 MiB/s)  batch p50=   84.0us  p99=   103.1us
  nats JS File pull   (default sync=2m)                           645746 msgs/s (   39.4 MiB/s)  batch p50= 1383.3us  p99=  2061.8us
  rvisor Ring fetch   (WAL fdatasync)                           10003517 msgs/s (  610.6 MiB/s)  batch p50=   85.1us  p99=   106.5us
  nats JS File pull   (sync_interval=always)                      659285 msgs/s (   40.2 MiB/s)  batch p50= 1553.0us  p99=  1553.0us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                       1773583 msgs/s (  433.0 MiB/s)  batch p50=   33.1us  p99=    57.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 858315 msgs/s (  209.5 MiB/s)  batch p50=   72.2us  p99=   105.3us
  nats JS Memory pub  (bounded stream, pipelined)                 324313 msgs/s (   79.2 MiB/s)  batch p50=  168.9us  p99=   847.7us
  rvisor Ring append  (WAL buffered, durable=true)               1334850 msgs/s (  325.9 MiB/s)  batch p50=   45.1us  p99=    73.5us
  nats JS File pub    (default sync=2m, buffered)                 278807 msgs/s (   68.1 MiB/s)  batch p50=  213.6us  p99=   602.2us
  rvisor Ring append  (WAL fdatasync, durable=true)               306174 msgs/s (   74.7 MiB/s)  batch p50=  205.6us  p99=   235.3us
  nats JS File pub    (sync_interval=always fsync)                  8493 msgs/s (    2.1 MiB/s)  batch p50= 7414.9us  p99=  7639.7us
  rvisor Ring fetch   (mem, durable=false)                       2132720 msgs/s (  520.7 MiB/s)  batch p50=   27.9us  p99=    43.4us
  nats JS Memory pull (ack_policy=none)                           392567 msgs/s (   95.8 MiB/s)  batch p50=  150.5us  p99=   292.6us
  rvisor Ring fetch   (WAL buffered)                             2202141 msgs/s (  537.6 MiB/s)  batch p50=   27.3us  p99=    44.2us
  nats JS File pull   (default sync=2m)                           321136 msgs/s (   78.4 MiB/s)  batch p50=  179.5us  p99=   245.6us
  rvisor Ring fetch   (WAL fdatasync)                            2082865 msgs/s (  508.5 MiB/s)  batch p50=   28.2us  p99=    41.5us
  nats JS File pull   (sync_interval=always)                      315186 msgs/s (   76.9 MiB/s)  batch p50=  179.2us  p99=   206.5us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       3199389 msgs/s (  781.1 MiB/s)  batch p50=   72.4us  p99=   261.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1256272 msgs/s (  306.7 MiB/s)  batch p50=  197.7us  p99=   234.1us
  nats JS Memory pub  (bounded stream, pipelined)                 438823 msgs/s (  107.1 MiB/s)  batch p50=  480.0us  p99=  1483.3us
  rvisor Ring append  (WAL buffered, durable=true)               2013150 msgs/s (  491.5 MiB/s)  batch p50=  119.6us  p99=   295.8us
  nats JS File pub    (default sync=2m, buffered)                 338515 msgs/s (   82.6 MiB/s)  batch p50=  704.5us  p99=  1462.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               830246 msgs/s (  202.7 MiB/s)  batch p50=  298.4us  p99=   363.7us
  nats JS File pub    (sync_interval=always fsync)                  8605 msgs/s (    2.1 MiB/s)  batch p50=29638.8us  p99= 29638.8us
  rvisor Ring fetch   (mem, durable=false)                       4524287 msgs/s ( 1104.6 MiB/s)  batch p50=   49.1us  p99=    69.9us
  nats JS Memory pull (ack_policy=none)                           577633 msgs/s (  141.0 MiB/s)  batch p50=  392.9us  p99=  1609.0us
  rvisor Ring fetch   (WAL buffered)                             4362809 msgs/s ( 1065.1 MiB/s)  batch p50=   50.4us  p99=    76.0us
  nats JS File pull   (default sync=2m)                           478241 msgs/s (  116.8 MiB/s)  batch p50=  455.9us  p99=   975.7us
  rvisor Ring fetch   (WAL fdatasync)                            4437040 msgs/s ( 1083.3 MiB/s)  batch p50=   49.4us  p99=    72.5us
  nats JS File pull   (sync_interval=always)                      494268 msgs/s (  120.7 MiB/s)  batch p50=  407.3us  p99=   407.3us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4188761 msgs/s ( 1022.6 MiB/s)  batch p50=  216.0us  p99=   549.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                1491843 msgs/s (  364.2 MiB/s)  batch p50=  657.2us  p99=   733.2us
  nats JS Memory pub  (bounded stream, pipelined)                 551668 msgs/s (  134.7 MiB/s)  batch p50= 1800.4us  p99=  2531.9us
  rvisor Ring append  (WAL buffered, durable=true)               2464585 msgs/s (  601.7 MiB/s)  batch p50=  388.8us  p99=   587.4us
  nats JS File pub    (default sync=2m, buffered)                 351392 msgs/s (   85.8 MiB/s)  batch p50= 2840.0us  p99=  3841.8us
  rvisor Ring append  (WAL fdatasync, durable=true)              1457959 msgs/s (  355.9 MiB/s)  batch p50=  683.6us  p99=  1017.1us
  nats JS File pub    (sync_interval=always fsync)                  8604 msgs/s (    2.1 MiB/s)  batch p50=119020.6us  p99=119020.6us
  rvisor Ring fetch   (mem, durable=false)                       5501605 msgs/s ( 1343.2 MiB/s)  batch p50=  146.5us  p99=   182.4us
  nats JS Memory pull (ack_policy=none)                           706457 msgs/s (  172.5 MiB/s)  batch p50= 1287.0us  p99=  2125.0us
  rvisor Ring fetch   (WAL buffered)                             5564099 msgs/s ( 1358.4 MiB/s)  batch p50=  144.2us  p99=   180.6us
  nats JS File pull   (default sync=2m)                           545109 msgs/s (  133.1 MiB/s)  batch p50= 1576.9us  p99=  2194.9us
  rvisor Ring fetch   (WAL fdatasync)                            5575080 msgs/s ( 1361.1 MiB/s)  batch p50=  150.8us  p99=   210.0us
  nats JS File pull   (sync_interval=always)                      463306 msgs/s (  113.1 MiB/s)  batch p50= 2210.1us  p99=  2210.1us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        966495 msgs/s (  943.8 MiB/s)  batch p50=   63.2us  p99=    93.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                 707339 msgs/s (  690.8 MiB/s)  batch p50=   87.9us  p99=   124.6us
  nats JS Memory pub  (bounded stream, pipelined)                 249014 msgs/s (  243.2 MiB/s)  batch p50=  224.3us  p99=   852.0us
  rvisor Ring append  (WAL buffered, durable=true)                557597 msgs/s (  544.5 MiB/s)  batch p50=  110.3us  p99=   157.5us
  nats JS File pub    (default sync=2m, buffered)                 211688 msgs/s (  206.7 MiB/s)  batch p50=  271.4us  p99=   731.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               208910 msgs/s (  204.0 MiB/s)  batch p50=  298.8us  p99=   332.4us
  nats JS File pub    (sync_interval=always fsync)                  8096 msgs/s (    7.9 MiB/s)  batch p50= 7841.9us  p99=  7910.7us
  rvisor Ring fetch   (mem, durable=false)                       1399334 msgs/s ( 1366.5 MiB/s)  batch p50=   42.4us  p99=    65.9us
  nats JS Memory pull (ack_policy=none)                           309016 msgs/s (  301.8 MiB/s)  batch p50=  200.8us  p99=   348.8us
  rvisor Ring fetch   (WAL buffered)                             1380675 msgs/s ( 1348.3 MiB/s)  batch p50=   43.4us  p99=    65.7us
  nats JS File pull   (default sync=2m)                           255340 msgs/s (  249.4 MiB/s)  batch p50=  210.5us  p99=   551.7us
  rvisor Ring fetch   (WAL fdatasync)                            1338368 msgs/s ( 1307.0 MiB/s)  batch p50=   43.7us  p99=    70.8us
  nats JS File pull   (sync_interval=always)                      162018 msgs/s (  158.2 MiB/s)  batch p50=  236.2us  p99=   260.2us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1533445 msgs/s ( 1497.5 MiB/s)  batch p50=  159.2us  p99=   341.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                1075073 msgs/s ( 1049.9 MiB/s)  batch p50=  236.3us  p99=   285.7us
  nats JS Memory pub  (bounded stream, pipelined)                 355212 msgs/s (  346.9 MiB/s)  batch p50=  644.5us  p99=  1476.2us
  rvisor Ring append  (WAL buffered, durable=true)                681505 msgs/s (  665.5 MiB/s)  batch p50=  366.7us  p99=   536.5us
  nats JS File pub    (default sync=2m, buffered)                 252778 msgs/s (  246.9 MiB/s)  batch p50=  877.5us  p99=  1858.0us
  rvisor Ring append  (WAL fdatasync, durable=true)               402629 msgs/s (  393.2 MiB/s)  batch p50=  636.8us  p99=   738.6us
  nats JS File pub    (sync_interval=always fsync)                  8152 msgs/s (    8.0 MiB/s)  batch p50=31006.8us  p99= 31006.8us
  rvisor Ring fetch   (mem, durable=false)                       2301796 msgs/s ( 2247.8 MiB/s)  batch p50=   97.9us  p99=   129.0us
  nats JS Memory pull (ack_policy=none)                           460865 msgs/s (  450.1 MiB/s)  batch p50=  511.1us  p99=  1410.5us
  rvisor Ring fetch   (WAL buffered)                             2349267 msgs/s ( 2294.2 MiB/s)  batch p50=   96.9us  p99=   130.3us
  nats JS File pull   (default sync=2m)                           384373 msgs/s (  375.4 MiB/s)  batch p50=  503.8us  p99=  2587.3us
  rvisor Ring fetch   (WAL fdatasync)                            1871194 msgs/s ( 1827.3 MiB/s)  batch p50=  118.2us  p99=   160.8us
  nats JS File pull   (sync_interval=always)                      262534 msgs/s (  256.4 MiB/s)  batch p50=  495.4us  p99=   495.4us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1435289 msgs/s ( 1401.6 MiB/s)  batch p50=  684.9us  p99=   802.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                1261548 msgs/s ( 1232.0 MiB/s)  batch p50=  800.2us  p99=   870.3us
  nats JS Memory pub  (bounded stream, pipelined)                 399625 msgs/s (  390.3 MiB/s)  batch p50= 1996.8us  p99=  3823.4us
  rvisor Ring append  (WAL buffered, durable=true)                697693 msgs/s (  681.3 MiB/s)  batch p50= 1424.7us  p99=  1635.8us
  nats JS File pub    (default sync=2m, buffered)                 305297 msgs/s (  298.1 MiB/s)  batch p50= 3328.3us  p99=  4124.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               512061 msgs/s (  500.1 MiB/s)  batch p50= 1952.9us  p99=  2291.7us
  nats JS File pub    (sync_interval=always fsync)                  8229 msgs/s (    8.0 MiB/s)  batch p50=124433.3us  p99=124433.3us
  rvisor Ring fetch   (mem, durable=false)                       1909017 msgs/s ( 1864.3 MiB/s)  batch p50=  449.8us  p99=   573.4us
  nats JS Memory pull (ack_policy=none)                           596423 msgs/s (  582.4 MiB/s)  batch p50= 1565.5us  p99=  1997.9us
  rvisor Ring fetch   (WAL buffered)                             1710286 msgs/s ( 1670.2 MiB/s)  batch p50=  482.1us  p99=   664.4us
  nats JS File pull   (default sync=2m)                           416759 msgs/s (  407.0 MiB/s)  batch p50= 1786.7us  p99=  4506.6us
  rvisor Ring fetch   (WAL fdatasync)                            2294509 msgs/s ( 2240.7 MiB/s)  batch p50=  383.9us  p99=   465.5us
  nats JS File pull   (sync_interval=always)                      370852 msgs/s (  362.2 MiB/s)  batch p50= 2761.0us  p99=  2761.0us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        416058 msgs/s ( 1625.2 MiB/s)  batch p50=  148.5us  p99=   195.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                 372139 msgs/s ( 1453.7 MiB/s)  batch p50=  163.2us  p99=   329.2us
  nats JS Memory pub  (bounded stream, pipelined)                 142216 msgs/s (  555.5 MiB/s)  batch p50=  373.2us  p99=  1333.5us
  rvisor Ring append  (WAL buffered, durable=true)                188467 msgs/s (  736.2 MiB/s)  batch p50=  336.7us  p99=   384.8us
  nats JS File pub    (default sync=2m, buffered)                 115737 msgs/s (  452.1 MiB/s)  batch p50=  444.4us  p99=  1232.7us
  rvisor Ring append  (WAL fdatasync, durable=true)               102460 msgs/s (  400.2 MiB/s)  batch p50=  626.6us  p99=   659.8us
  nats JS File pub    (sync_interval=always fsync)                  6704 msgs/s (   26.2 MiB/s)  batch p50= 9483.4us  p99=  9593.8us
  rvisor Ring fetch   (mem, durable=false)                        688825 msgs/s ( 2690.7 MiB/s)  batch p50=   86.6us  p99=   119.8us
  nats JS Memory pull (ack_policy=none)                           193886 msgs/s (  757.4 MiB/s)  batch p50=  307.8us  p99=   428.6us
  rvisor Ring fetch   (WAL buffered)                              654099 msgs/s ( 2555.1 MiB/s)  batch p50=   88.5us  p99=   134.0us
  nats JS File pull   (default sync=2m)                           160560 msgs/s (  627.2 MiB/s)  batch p50=  282.6us  p99=  1538.9us
  rvisor Ring fetch   (WAL fdatasync)                             650080 msgs/s ( 2539.4 MiB/s)  batch p50=   87.0us  p99=   123.1us
  nats JS File pull   (sync_interval=always)                      122018 msgs/s (  476.6 MiB/s)  batch p50=  306.5us  p99=   355.9us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        388720 msgs/s ( 1518.4 MiB/s)  batch p50=  658.3us  p99=   699.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 528193 msgs/s ( 2063.3 MiB/s)  batch p50=  449.1us  p99=   694.9us
  nats JS Memory pub  (bounded stream, pipelined)                 186950 msgs/s (  730.3 MiB/s)  batch p50= 1277.0us  p99=  2201.7us
  rvisor Ring append  (WAL buffered, durable=true)                186942 msgs/s (  730.2 MiB/s)  batch p50= 1358.7us  p99=  1461.4us
  nats JS File pub    (default sync=2m, buffered)                 156831 msgs/s (  612.6 MiB/s)  batch p50= 1441.6us  p99=  2345.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               132970 msgs/s (  519.4 MiB/s)  batch p50= 1916.0us  p99=  2016.1us
  nats JS File pub    (sync_interval=always fsync)                  6804 msgs/s (   26.6 MiB/s)  batch p50=37520.2us  p99= 37520.2us
  rvisor Ring fetch   (mem, durable=false)                        542267 msgs/s ( 2118.2 MiB/s)  batch p50=  429.3us  p99=   572.8us
  nats JS Memory pull (ack_policy=none)                           260796 msgs/s ( 1018.7 MiB/s)  batch p50= 1047.3us  p99=  1209.2us
  rvisor Ring fetch   (WAL buffered)                              533637 msgs/s ( 2084.5 MiB/s)  batch p50=  434.0us  p99=   567.4us
  nats JS File pull   (default sync=2m)                           227399 msgs/s (  888.3 MiB/s)  batch p50=  728.4us  p99=  1987.2us
  rvisor Ring fetch   (WAL fdatasync)                             620790 msgs/s ( 2425.0 MiB/s)  batch p50=  356.4us  p99=   498.7us
  nats JS File pull   (sync_interval=always)                      137749 msgs/s (  538.1 MiB/s)  batch p50= 1601.2us  p99=  1601.2us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        419195 msgs/s ( 1637.5 MiB/s)  batch p50= 2432.4us  p99=  2475.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 568126 msgs/s ( 2219.2 MiB/s)  batch p50= 1742.0us  p99=  1783.1us
  nats JS Memory pub  (bounded stream, pipelined)                 210966 msgs/s (  824.1 MiB/s)  batch p50= 4495.2us  p99=  5884.8us
  rvisor Ring append  (WAL buffered, durable=true)                190586 msgs/s (  744.5 MiB/s)  batch p50= 5373.7us  p99=  5421.1us
  nats JS File pub    (default sync=2m, buffered)                 183324 msgs/s (  716.1 MiB/s)  batch p50= 5511.7us  p99=  5824.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               132228 msgs/s (  516.5 MiB/s)  batch p50= 7703.8us  p99=  8006.7us
  nats JS File pub    (sync_interval=always fsync)                  6260 msgs/s (   24.5 MiB/s)  batch p50=163575.8us  p99=163575.8us
  rvisor Ring fetch   (mem, durable=false)                        529149 msgs/s ( 2067.0 MiB/s)  batch p50= 1404.5us  p99=  1720.1us
  nats JS Memory pull (ack_policy=none)                           310108 msgs/s ( 1211.4 MiB/s)  batch p50= 2593.1us  p99=  4221.3us
  rvisor Ring fetch   (WAL buffered)                              506095 msgs/s ( 1976.9 MiB/s)  batch p50= 1343.7us  p99=  1728.9us
  nats JS File pull   (default sync=2m)                           243236 msgs/s (  950.1 MiB/s)  batch p50= 3506.1us  p99=  4136.4us
  rvisor Ring fetch   (WAL fdatasync)                             605807 msgs/s ( 2366.4 MiB/s)  batch p50= 1460.9us  p99=  1994.1us
  nats JS File pull   (sync_interval=always)                      135310 msgs/s (  528.6 MiB/s)  batch p50= 7567.6us  p99=  7567.6us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                13670212 msgs/s (  834.4 MiB/s)  wave p50=  551.1us  p99=  1238.5us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2021087 msgs/s ( 1973.7 MiB/s)  wave p50=  768.6us  p99=  1593.0us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   948410 msgs/s | put=  2630206 (p50=  22.9us) | consume=  1483243 (p50=  25.9us, p99=   43.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   687022 msgs/s | put=  2541160 (p50=  25.1us) | consume=   941588 (p50=  51.5us, p99=   76.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   212899 msgs/s | put=   367403 (p50= 150.0us) | consume=   506261 (p50= 116.3us, p99=  166.8us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   123241 msgs/s | put=   360381 (p50= 150.3us) | consume=   187288 (p50= 316.5us, p99= 1108.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   860870 msgs/s | put=  2641231 (p50=  22.8us) | consume=  1277132 (p50= 133.4us, p99= 3705.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   116629 msgs/s | put=   331552 (p50= 161.5us) | consume=   179918 (p50=1347.2us, p99= 2785.8us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  2044311 msgs/s | put=  7623610 (p50=  31.7us) | consume=  2793368 (p50=  44.2us, p99=   70.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=  1428833 msgs/s | put=  7476107 (p50=  32.6us) | consume=  1766434 (p50=  97.1us, p99=  151.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   261047 msgs/s | put=   433498 (p50= 478.1us) | consume=   656207 (p50= 345.3us, p99=  834.7us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   162271 msgs/s | put=   458133 (p50= 459.9us) | consume=   251273 (p50= 902.3us, p99= 2217.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1533769 msgs/s | put=  7542538 (p50=  31.6us) | consume=  1925272 (p50= 355.0us, p99= 2935.2us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   123218 msgs/s | put=   438722 (p50= 481.9us) | consume=   171340 (p50=6000.8us, p99= 8387.2us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   497069 msgs/s | put=  1438586 (p50=  42.9us) | consume=   759494 (p50=  48.4us, p99=   70.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   407537 msgs/s | put=  1494507 (p50=  41.3us) | consume=   560334 (p50=  76.3us, p99=  100.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   124266 msgs/s | put=   220402 (p50= 251.5us) | consume=   284895 (p50= 209.0us, p99=  703.4us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    93074 msgs/s | put=   231977 (p50= 232.6us) | consume=   155438 (p50= 386.2us, p99=  896.0us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   509164 msgs/s | put=  1439476 (p50=  42.9us) | consume=   787832 (p50= 177.5us, p99= 4405.5us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=    92688 msgs/s | put=   215359 (p50= 257.8us) | consume=   162721 (p50=1519.6us, p99= 2784.3us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   958332 msgs/s | put=  2632801 (p50=  82.3us) | consume=  1506805 (p50= 113.6us, p99=  163.0us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   842052 msgs/s | put=  3365908 (p50=  74.1us) | consume=  1122992 (p50= 148.6us, p99=  177.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   187094 msgs/s | put=   300157 (p50= 720.8us) | consume=   496691 (p50= 488.9us, p99=  572.5us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   129846 msgs/s | put=   311983 (p50= 679.9us) | consume=   222415 (p50=1013.0us, p99= 2079.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   911456 msgs/s | put=  3080999 (p50=  79.9us) | consume=  1294371 (p50= 461.5us, p99= 2808.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   108646 msgs/s | put=   286151 (p50= 751.5us) | consume=   175145 (p50=5564.6us, p99= 9159.2us)
ok
test bench_5_durable_writes ... 
=== [5] Durable writes: rvisor WAL buffered and fdatasync vs Valkey appendfsync=always ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          47533 ops/s     op p50=   20.4us  p99=    36.8us
  CounterAdd 1c P=1   rvisor WAL fdatasync                          7249 ops/s     op p50=  136.2us  p99=   176.3us
  INCRBY     1c P=1   valkey appendfsync=always                     6989 ops/s     op p50=  142.7us  p99=   172.8us
  CounterAdd 1c P=16  rvisor WAL buffered                         520285 ops/s     wave p50=   29.8us  p99=    48.8us
  CounterAdd 1c P=16  rvisor WAL fdatasync                        115789 ops/s     wave p50=  134.7us  p99=   191.3us
  INCRBY     1c P=16  valkey appendfsync=always                    95921 ops/s     wave p50=  158.0us  p99=   229.1us
  DictPut    1c P=1   rvisor WAL buffered                          45859 ops/s     op p50=   21.0us  p99=    38.9us
  DictPut    1c P=1   rvisor WAL fdatasync                          7467 ops/s     op p50=  130.1us  p99=   175.4us
  SET        1c P=1   valkey appendfsync=always                     6934 ops/s     op p50=  143.1us  p99=   198.5us
  DictPut    1c B=64  rvisor WAL buffered                        1474271 keys/s    batch p50=   42.0us  p99=    65.2us
  DictPut    1c B=64  rvisor WAL fdatasync                        329668 keys/s    batch p50=  191.7us  p99=   226.3us
  MSET       1c B=64  valkey appendfsync=always                   320478 keys/s    batch p50=  196.8us  p99=   230.2us
  Lock       1c       rvisor WAL buffered                          15878 cyc/s     cycle p50=   61.2us  p99=    84.6us
  Lock       1c       rvisor WAL fdatasync                          3435 cyc/s     cycle p50=  286.7us  p99=   341.8us
  Lock       1c       valkey appendfsync=always                     3250 cyc/s     cycle p50=  305.3us  p99=   363.2us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        183985 ops/s     op p50=   77.5us  p99=   214.9us
  CounterAdd 16c P=1   rvisor WAL fdatasync                        52623 ops/s     op p50=  292.3us  p99=   521.1us
  INCRBY     16c P=1   valkey appendfsync=always                   55999 ops/s     op p50=  261.7us  p99=   506.4us
  CounterAdd 16c P=16  rvisor WAL buffered                       1561028 ops/s     wave p50=  118.3us  p99=   590.6us
  CounterAdd 16c P=16  rvisor WAL fdatasync                       636599 ops/s     wave p50=  364.5us  p99=   672.3us
  INCRBY     16c P=16  valkey appendfsync=always                  467414 ops/s     wave p50=  491.2us  p99=   954.0us
  DictPut    16c P=1   rvisor WAL buffered                        154650 ops/s     op p50=   88.1us  p99=   296.2us
  DictPut    16c P=1   rvisor WAL fdatasync                        49260 ops/s     op p50=  314.0us  p99=   574.8us
  SET        16c P=1   valkey appendfsync=always                   52251 ops/s     op p50=  282.6us  p99=   552.9us
  DictPut    16c B=64  rvisor WAL buffered                       2163709 keys/s    batch p50=  467.9us  p99=  1762.3us
  DictPut    16c B=64  rvisor WAL fdatasync                      1173271 keys/s    batch p50=  878.8us  p99=  1119.1us
  MSET       16c B=64  valkey appendfsync=always                 1419222 keys/s    batch p50=  643.0us  p99=  1257.6us
  Lock       16c       rvisor WAL buffered                         65966 cyc/s     cycle p50=  213.9us  p99=   481.9us
  Lock       16c       rvisor WAL fdatasync                        21629 cyc/s     cycle p50=  677.4us  p99=  1094.8us
  Lock       16c       valkey appendfsync=always                   17228 cyc/s     cycle p50=  876.7us  p99=  1326.1us
ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 20.85s

step=comparator-3 exit=0
```
