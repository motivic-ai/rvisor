# `rvisor-infra-data` Comparator Benchmarks (`valkey-server` 7.2 & `nats-server` 2.10)

## Environment & Reproducibility

- **Commit (benchmark code):** `5ac67e1f4159ca049405bbec8fdfea3fc3b3ffba`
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

## 1. `Dict` vs Valkey 7.2

### 1A. Single-Key SET / GET (`durable=false` Memory vs Valkey `appendonly=no`, TCP Loopback)

| Op | Value | Conns | Pipeline | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| SET | 64 B | 1 | 1 | 12,760–13,249 ops/s | 11,952–12,329 ops/s | **1.07×** | 72.2–74.1 µs / 117.2–132.6 µs | 77.3–80.0 µs / 124.8–138.3 µs |
| GET | 64 B | 1 | 1 | 12,702–13,378 ops/s | 11,736–12,009 ops/s | **1.10×** | 71.7–76.0 µs / 117.1–124.2 µs | 79.8–81.2 µs / 132.9–142.8 µs |
| SET | 64 B | 1 | 64 | 679,417–685,249 ops/s | 611,669–621,658 ops/s | **1.11×** | 88.8–91.4 µs / 142.2–168.5 µs | 97.8–100.8 µs / 152.9–182.7 µs |
| GET | 64 B | 1 | 64 | 713,579–723,957 ops/s | 617,075–640,769 ops/s | **1.14×** | 84.3–85.6 µs / 132.5–150.1 µs | 94.7–97.8 µs / 143.7–196.1 µs |
| SET | 64 B | 16 | 1 | 142,902–148,350 ops/s | 33,783–34,299 ops/s | **4.36×** | 106.1–109.7 µs / 158.2–180.5 µs | 458.8–461.7 µs / 535.9–593.8 µs |
| GET | 64 B | 16 | 1 | 145,150–150,614 ops/s | 31,926–34,935 ops/s | **4.59×** | 106.3–108.2 µs / 158.2–165.5 µs | 450.8–506.8 µs / 548.7–606.0 µs |
| SET | 64 B | 16 | 16 | 927,234–1,018,757 ops/s | 438,442–499,108 ops/s | **2.21×** | 232.5–255.2 µs / 522.0–583.2 µs | 503.3–579.1 µs / 612.0–726.3 µs |
| GET | 64 B | 16 | 16 | 2,100,618–2,211,498 ops/s | 444,800–512,950 ops/s | **4.67×** | 110.4–116.9 µs / 161.5–182.3 µs | 490.4–570.0 µs / 588.3–687.3 µs |
| SET | 1024 B | 1 | 1 | 12,388–12,667 ops/s | 10,668–12,018 ops/s | **1.07×** | 75.0–77.2 µs / 128.0–136.8 µs | 79.8–89.7 µs / 133.2–150.7 µs |
| GET | 1024 B | 1 | 1 | 13,160–13,924 ops/s | 7,816–11,824 ops/s | **1.14×** | 72.1–80.7 µs / 119.5–156.7 µs | 80.9–118.9 µs / 141.6–297.5 µs |
| SET | 1024 B | 1 | 64 | 486,208–581,661 ops/s | 285,708–304,074 ops/s | **1.91×** | 106.5–122.9 µs / 163.3–260.6 µs | 209.3–223.4 µs / 262.5–367.8 µs |
| GET | 1024 B | 1 | 64 | 578,857–627,125 ops/s | 511,429–576,979 ops/s | **1.09×** | 95.7–102.3 µs / 186.3–206.3 µs | 106.4–117.0 µs / 163.2–221.0 µs |
| SET | 1024 B | 16 | 1 | 143,137–148,997 ops/s | 33,609–34,951 ops/s | **4.27×** | 108.4–109.6 µs / 161.7–169.1 µs | 453.4–471.7 µs / 516.8–582.7 µs |
| GET | 1024 B | 16 | 1 | 143,422–149,501 ops/s | 31,172–34,431 ops/s | **4.32×** | 107.6–109.5 µs / 157.6–165.9 µs | 459.2–507.8 µs / 560.6–692.5 µs |
| SET | 1024 B | 16 | 16 | 686,710–962,300 ops/s | 407,858–470,784 ops/s | **2.14×** | 244.7–342.5 µs / 549.9–834.3 µs | 532.2–616.7 µs / 656.3–805.9 µs |
| GET | 1024 B | 16 | 16 | 1,857,534–2,046,266 ops/s | 429,912–450,015 ops/s | **4.67×** | 119.4–126.1 µs / 174.3–210.4 µs | 557.3–583.1 µs / 689.4–752.8 µs |

*Latency is per-operation RTT for `P=1`, and per-wave RTT (all `P` pipelined ops) for `P=16`/`P=64`.*

### 1B. Batch `DictPut`/`DictGet` (`batch=64`) vs Valkey `MSET`/`MGET` (`batch=64`, Memory, TCP Loopback)

| Op | Value | Conns | Batch | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` batch p50 / p99 | `valkey` batch p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| PUT/MSET | 64 B | 1 | 64 | 650,312–716,501 keys/s | 630,396–683,414 keys/s | 0.98× | 84.8–94.7 µs / 132.1–181.6 µs | 90.5–96.8 µs / 145.4–173.4 µs |
| GET/MGET | 64 B | 1 | 64 | 694,101–756,383 keys/s | 647,400–695,907 keys/s | **1.09×** | 81.0–87.4 µs / 124.1–158.9 µs | 87.6–93.5 µs / 146.0–162.8 µs |
| PUT/MSET | 64 B | 16 | 64 | 2,420,076–2,615,009 keys/s | 1,744,990–1,823,477 keys/s | **1.38×** | 143.9–151.0 µs / 1666.1–1857.6 µs | 546.7–572.4 µs / 722.0–745.0 µs |
| GET/MGET | 64 B | 16 | 64 | 8,052,474–8,374,838 keys/s | 1,868,879–1,897,884 keys/s | **4.38×** | 117.6–121.4 µs / 167.1–180.3 µs | 524.4–536.4 µs / 645.5–794.2 µs |
| PUT/MSET | 1024 B | 1 | 64 | 550,509–602,070 keys/s | 521,323–565,696 keys/s | 1.03× | 100.4–109.3 µs / 183.8–216.3 µs | 107.3–116.6 µs / 161.8–182.3 µs |
| GET/MGET | 1024 B | 1 | 64 | 554,027–637,456 keys/s | 566,139–599,882 keys/s | **1.07×** | 94.6–104.2 µs / 158.9–250.2 µs | 99.9–108.2 µs / 180.7–217.6 µs |
| PUT/MSET | 1024 B | 16 | 64 | 2,032,505–2,082,316 keys/s | 1,249,222–1,262,892 keys/s | **1.65×** | 214.0–239.9 µs / 1921.6–2086.4 µs | 776.3–800.9 µs / 1011.0–1219.0 µs |
| GET/MGET | 1024 B | 16 | 64 | 5,273,347–5,498,268 keys/s | 1,302,585–1,382,845 keys/s | **3.94×** | 176.9–184.2 µs / 269.8–318.4 µs | 702.7–749.6 µs / 1236.1–1373.0 µs |

### 1C. Durability Comparison (`64 B` SET/DictPut, TCP Loopback)

| Workload | System & Durability | Throughput (min–max) | Median | p50 (min–max) | p99 (min–max) |
|---|---|---:|---:|---:|---:|
| 64 B, 1c, P=1 | rvisor (`durable=false`, memory) | 12,004–13,243 ops/s | 13,061 ops/s | 72.0–81.0 µs | 127.3–142.5 µs |
| 64 B, 1c, P=1 | rvisor (`durable=true`, WAL buffered) | 11,261–11,916 ops/s | 11,573 ops/s | 80.5–85.3 µs | 137.5–147.0 µs |
| 64 B, 1c, P=1 | rvisor (`durable=true`, WAL fdatasync) | 837–859 ops/s | 848 ops/s | 1154.4–1176.5 µs | 1403.5–1561.6 µs |
| 64 B, 1c, P=1 | valkey (`appendonly=no`, memory) | 11,018–12,028 ops/s | 11,861 ops/s | 80.3–86.5 µs | 142.3–150.1 µs |
| 64 B, 1c, P=1 | valkey (`appendfsync=always`, fsync) | 490–859 ops/s | 857 ops/s | 1146.7–1443.8 µs | 1.42–10.44 ms |
| 64 B, 16c, P=1 | rvisor (`durable=false`, memory) | 142,171–153,817 ops/s | 144,220 ops/s | 107.3–108.9 µs | 170.6–174.9 µs |
| 64 B, 16c, P=1 | rvisor (`durable=true`, WAL buffered) | 83,221–86,806 ops/s | 84,843 ops/s | 136.3–142.0 µs | 560.2–597.8 µs |
| 64 B, 16c, P=1 | rvisor (`durable=true`, WAL fdatasync group-commit) | 5,659–6,024 ops/s | 6,011 ops/s | 2640.2–2768.6 µs | 3251.6–5013.5 µs |
| 64 B, 16c, P=1 | valkey (`appendonly=no`, memory) | 32,848–34,501 ops/s | 33,387 ops/s | 454.0–468.5 µs | 532.0–867.7 µs |
| 64 B, 16c, P=1 | valkey (`appendfsync=always`, fsync) | 8,279–9,390 ops/s | 8,389 ops/s | 1577.7–1712.6 µs | 2866.4–3783.7 µs |
| 64 B, 16c, B=64 | rvisor (`durable=true`, WAL fdatasync group-commit) | 166,986–337,285 keys/s | 330,021 keys/s | 2916.4–3037.0 µs | 3.46–98.17 ms |
| 64 B, 16c, B=64 | valkey MSET (`appendfsync=always`, fsync) | 406,795–488,527 keys/s | 470,372 keys/s | 1781.0–2265.7 µs | 3652.4–6160.8 µs |

## 2. `Counter` vs Valkey 7.2

### 2A & 2B. `CounterAdd` vs Valkey `INCRBY` (Memory vs Durable `fdatasync`, TCP Loopback)

| Durability | Conns | Pipeline | `rvisor` Throughput (min–max) | `valkey` Throughput (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Memory (`durable=false` / `appendonly=no`) | 1 | 1 | 12,178–13,097 ops/s | 11,500–11,976 ops/s | **1.07×** | 73.0–77.4 µs / 123.0–138.3 µs | 79.8–83.9 µs / 128.6–152.3 µs |
| Memory (`durable=false` / `appendonly=no`) | 1 | 64 | 739,948–758,389 ops/s | 619,656–650,838 ops/s | **1.22×** | 81.2–83.5 µs / 125.7–145.1 µs | 95.6–99.5 µs / 138.2–173.7 µs |
| Memory (`durable=false` / `appendonly=no`) | 16 | 1 | 144,346–176,584 ops/s | 29,041–34,691 ops/s | **4.92×** | 102.8–108.4 µs / 156.5–171.9 µs | 457.0–526.2 µs / 533.2–1078.9 µs |
| Memory (`durable=false` / `appendonly=no`) | 16 | 16 | 2,158,119–2,949,455 ops/s | 429,930–499,528 ops/s | **4.94×** | 61.1–111.4 µs / 180.4–236.7 µs | 502.7–578.4 µs / 592.4–812.4 µs |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 1 | 1 | 715–766 ops/s | 796–863 ops/s | 0.88× | 1262.0–1300.2 µs / 1739.7–5210.4 µs | 1146.1–1152.0 µs / 1348.8–2185.2 µs |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 16 | 1 | 4,880–5,627 ops/s | 8,718–9,357 ops/s | 0.55× | 2845.7–2966.4 µs / 3536.3–7600.4 µs | 1541.0–1654.8 µs / 2974.1–3322.4 µs |
| Durable (`WAL fdatasync` / `appendfsync=always`) | 16 | 16 | 3,286–5,486 ops/s | 100,882–129,002 ops/s | 0.04× | 41.96–47.99 ms / 51.55–327.05 ms | 1670.1–2191.4 µs / 2956.1–4181.8 µs |

### 2C. Bounded `Counter` (`min=0, max=1_000_000`) vs Valkey Lua `EVAL` Bounded Increment (Memory, `P=1`, TCP Loopback)

| Conns | Pipeline | `rvisor` BoundedCounter (min–max) | `valkey` Lua `EVAL` (min–max) | Ratio (med) | `rvisor` p50 / p99 | `valkey` p50 / p99 |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 11,591–12,865 ops/s | 8,777–10,122 ops/s | **1.18×** | 74.6–83.6 µs / 125.4–144.5 µs | 93.8–109.9 µs / 159.9–182.9 µs |
| 16 | 1 | 145,139–372,358 ops/s | 29,019–31,088 ops/s | **6.51×** | 18.8–108.3 µs / 106.8–176.8 µs | 495.7–516.6 µs / 640.5–779.4 µs |

## 3. `Lock` (Acquire + Check + Release) vs Valkey 7.2

Full 3-RPC cycle per iteration: `rvisor` `LockAcquire` + `LockCheck` + `LockRelease` (with monotonic fencing tokens; always commits acquire & release through `DataLog`) vs Valkey `SET key token NX PX 30000` + `GET key` + Lua `EVAL` compare-and-delete. Disjoint lock keys per connection at `16c`.

| Conns | System & Durability | Cycles/s (min–max) | Median | Cycle p50 (min–max) | Cycle p99 (min–max) |
|---:|---|---:|---:|---:|---:|
| 1 | rvisor Lock (`InMemory` log) | 4,077–4,259 cycles/s | 4,126 cycles/s | 228.6–238.6 µs | 335.9–367.5 µs |
| 1 | rvisor Lock (`WAL buffered`) | 4,015–4,159 cycles/s | 4,080 cycles/s | 233.8–245.1 µs | 350.4–384.1 µs |
| 1 | rvisor Lock (`WAL fdatasync` group-commit) | 370–424 cycles/s | 397 cycles/s | 2340.6–2572.9 µs | 2594.2–3586.7 µs |
| 1 | valkey Lock (`appendonly=no`, memory) | 3,653–4,024 cycles/s | 3,779 cycles/s | 258.9–296.1 µs | 389.9–534.3 µs |
| 1 | valkey Lock (`appendfsync=always`, fsync) | 227–422 cycles/s | 312 cycles/s | 2358.1–4055.4 µs | 2647.2–6976.7 µs |
| 16 | rvisor Lock (`InMemory` log) | 48,006–88,709 cycles/s | 49,958 cycles/s | 116.0–331.1 µs | 478.8–545.1 µs |
| 16 | rvisor Lock (`WAL buffered`) | 38,559–55,913 cycles/s | 39,102 cycles/s | 216.5–384.5 µs | 716.9–970.9 µs |
| 16 | rvisor Lock (`WAL fdatasync` group-commit) | 2,164–2,954 cycles/s | 2,857 cycles/s | 5374.0–6970.0 µs | 6.35–11.33 ms |
| 16 | valkey Lock (`appendonly=no`, memory) | 10,390–10,796 cycles/s | 10,717 cycles/s | 1454.2–1553.9 µs | 1670.3–2113.8 µs |
| 16 | valkey Lock (`appendfsync=always`, fsync) | 3,173–3,400 cycles/s | 3,377 cycles/s | 4482.9–4733.7 µs | 6102.8–9172.5 µs |

## 4. `Ring` & `Queue` vs NATS 2.10 (Core & JetStream)

### 4A-1. `Ring` Append (`durable=false`, 1 Batch/RTT) vs NATS Core (`PUB+SUB`) & JetStream Memory (TCP Loopback)

Every row uses the exact same in-flight message window `batch` per RTT: 1 `RingAppend(batch=B)` frame vs `B` pipelined NATS Core `PUB`s (timed publisher→server→subscriber end-to-end across 2 TCP connections) vs `B` pipelined JetStream Memory `PUB`s awaiting all `B` publish acks.

| Payload | Batch | `rvisor` Ring mem (min–max) | NATS Core `PUB+SUB` (min–max) | NATS JS Memory (min–max) | `rvisor` / Core | `rvisor` / JS Mem | `rvisor` MiB/s (med) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 697,091–715,694 msgs/s | 456,658–485,097 msgs/s | 318,135–323,362 msgs/s | **1.52×** | **2.22×** | 43.3 MiB/s |
| 64 B | 256 | 2,588,320–2,628,886 msgs/s | 1,457,348–1,501,434 msgs/s | 598,002–607,822 msgs/s | **1.74×** | **4.33×** | 158.5 MiB/s |
| 64 B | 1024 | 5,740,164–5,935,201 msgs/s | 2,710,433–3,078,846 msgs/s | 875,437–965,181 msgs/s | **1.99×** | **6.13×** | 354.3 MiB/s |
| 256 B | 64 | 655,233–676,803 msgs/s | 459,446–493,130 msgs/s | 276,495–315,335 msgs/s | **1.35×** | **2.33×** | 160.2 MiB/s |
| 256 B | 256 | 1,838,121–1,954,736 msgs/s | 1,233,123–1,357,686 msgs/s | 459,568–594,331 msgs/s | **1.43×** | **3.43×** | 471.6 MiB/s |
| 256 B | 1024 | 3,909,820–4,043,411 msgs/s | 2,428,406–2,504,859 msgs/s | 845,688–963,299 msgs/s | **1.63×** | **4.49×** | 985.4 MiB/s |
| 1024 B | 64 | 445,121–511,849 msgs/s | 365,234–428,814 msgs/s | 185,377–237,460 msgs/s | **1.22×** | **2.17×** | 499.7 MiB/s |
| 1024 B | 256 | 1,033,201–1,145,666 msgs/s | 788,291–1,083,996 msgs/s | 243,605–402,455 msgs/s | **1.15×** | **3.03×** | 1084.7 MiB/s |
| 1024 B | 1024 | 1,418,208–1,658,582 msgs/s | 1,664,073–1,846,383 msgs/s | 413,829–635,054 msgs/s | 0.84× | **2.77×** | 1436.3 MiB/s |
| 4096 B | 64 | 247,394–308,650 msgs/s | 241,787–330,532 msgs/s | 117,555–149,045 msgs/s | 0.92× | **2.12×** | 1132.3 MiB/s |
| 4096 B | 256 | 297,350–452,912 msgs/s | 370,066–615,163 msgs/s | 134,718–218,151 msgs/s | 0.72× | **2.07×** | 1651.6 MiB/s |
| 4096 B | 1024 | 416,581–463,791 msgs/s | 602,567–997,202 msgs/s | 161,094–229,470 msgs/s | 0.63× | **2.44×** | 1806.3 MiB/s |

*`rvisor` pipelined-batch ceiling (`pipe=8` concurrent batches in flight, matching `tests/bench.rs`): `64 B, B=1024` = **15,899,087–20,828,406 msgs/s** (970.4–1271.3 MiB/s, wave p50 337.5–381.9 µs); `1024 B, B=256` = **2,563,048–2,856,495 msgs/s** (2503.0–2789.5 MiB/s, wave p50 435.7–672.3 µs).*

### 4A-2. `Ring` Append Durable (WAL Buffered vs NATS JS File `sync=2m`, and WAL `fdatasync` vs NATS JS File `sync=always`)

NATS JetStream's default `-js -sd` file storage buffers writes in OS page cache (`sync_interval: 2m`), matching `rvisor` `WAL buffered`; NATS JetStream with `sync_interval: always` calls `fsync` per message, matching `rvisor` `WAL fdatasync` strict durability.

| Payload | Batch | `rvisor` WAL buf (min–max) | NATS JS File `sync=2m` (min–max) | Buf Ratio | `rvisor` WAL `fdatasync` (min–max) | NATS JS File `sync=always` (min–max) | Sync Ratio |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 593,573–607,327 msgs/s | 216,158–219,971 msgs/s | **2.77×** | 43,104–52,963 msgs/s | 954–1,008 msgs/s | **46×** |
| 64 B | 256 | 1,752,176–1,869,493 msgs/s | 365,858–385,489 msgs/s | **5.02×** | 163,132–205,004 msgs/s | 868–901 msgs/s | **194×** |
| 64 B | 1024 | 3,477,885–3,941,992 msgs/s | 453,944–470,755 msgs/s | **8.47×** | 439,491–664,277 msgs/s | 780–883 msgs/s | **736×** |
| 256 B | 64 | 436,905–500,976 msgs/s | 200,584–212,277 msgs/s | **2.43×** | 40,471–49,578 msgs/s | 594–780 msgs/s | **65×** |
| 256 B | 256 | 910,721–1,156,713 msgs/s | 292,191–340,950 msgs/s | **3.28×** | 97,380–172,333 msgs/s | 565–999 msgs/s | **155×** |
| 256 B | 1024 | 1,460,572–1,596,869 msgs/s | 433,246–446,267 msgs/s | **3.53×** | 308,597–544,388 msgs/s | 602–926 msgs/s | **537×** |
| 1024 B | 64 | 285,277–305,733 msgs/s | 148,003–167,245 msgs/s | **1.84×** | 31,242–43,622 msgs/s | 600–821 msgs/s | **45×** |
| 1024 B | 256 | 335,838–420,062 msgs/s | 176,309–268,569 msgs/s | **1.63×** | 66,201–139,017 msgs/s | 627–954 msgs/s | **106×** |
| 1024 B | 1024 | 404,953–465,359 msgs/s | 298,098–363,201 msgs/s | **1.38×** | 127,534–157,922 msgs/s | 478–952 msgs/s | **176×** |
| 4096 B | 64 | 128,082–139,019 msgs/s | 84,832–115,277 msgs/s | **1.20×** | 11,578–33,572 msgs/s | 495–722 msgs/s | **40×** |
| 4096 B | 256 | 95,098–129,281 msgs/s | 98,480–165,967 msgs/s | 0.77× | 30,969–43,357 msgs/s | 668–843 msgs/s | **58×** |
| 4096 B | 1024 | 110,546–122,087 msgs/s | 176,933–201,730 msgs/s | 0.60× | 37,458–65,072 msgs/s | 500–933 msgs/s | **89×** |

### 4A-3. `Ring` Fetch vs NATS JetStream Pull Consumer (`ack_policy=none`, TCP Loopback)

| Payload | Batch | `rvisor` Fetch mem (min–max) | NATS JS Mem pull (min–max) | Mem Ratio | `rvisor` Fetch WAL buf (min–max) | NATS JS File pull (min–max) | File Ratio | `rvisor` Fetch MiB/s (mem med) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 64 | 718,637–795,413 msgs/s | 332,551–343,596 msgs/s | **2.34×** | 763,809–790,918 msgs/s | 295,412–310,791 msgs/s | **2.57×** | 48.1 MiB/s |
| 64 B | 256 | 2,752,038–2,862,336 msgs/s | 767,481–776,005 msgs/s | **3.63×** | 2,818,755–2,895,803 msgs/s | 649,992–674,636 msgs/s | **4.41×** | 172.0 MiB/s |
| 64 B | 1024 | 7,164,540–7,308,908 msgs/s | 1,341,260–1,477,477 msgs/s | **5.13×** | 7,007,576–7,711,333 msgs/s | 1,118,120–1,187,903 msgs/s | **6.50×** | 443.5 MiB/s |
| 256 B | 64 | 714,610–757,338 msgs/s | 242,836–296,424 msgs/s | **2.78×** | 689,321–755,044 msgs/s | 237,967–258,576 msgs/s | **2.88×** | 177.7 MiB/s |
| 256 B | 256 | 2,291,837–2,517,160 msgs/s | 551,550–728,145 msgs/s | **3.64×** | 2,184,578–2,562,236 msgs/s | 483,516–572,202 msgs/s | **4.45×** | 607.9 MiB/s |
| 256 B | 1024 | 5,257,004–5,700,613 msgs/s | 979,793–1,246,167 msgs/s | **4.96×** | 5,503,213–6,113,729 msgs/s | 882,890–937,144 msgs/s | **6.09×** | 1359.7 MiB/s |
| 1024 B | 64 | 590,676–630,356 msgs/s | 215,800–252,709 msgs/s | **2.49×** | 602,369–621,750 msgs/s | 198,019–219,143 msgs/s | **3.04×** | 613.3 MiB/s |
| 1024 B | 256 | 1,453,534–1,859,748 msgs/s | 390,218–522,079 msgs/s | **3.40×** | 1,013,194–1,812,698 msgs/s | 311,335–427,432 msgs/s | **4.35×** | 1699.8 MiB/s |
| 1024 B | 1024 | 2,161,508–2,619,454 msgs/s | 627,123–836,390 msgs/s | **2.82×** | 1,773,741–2,600,512 msgs/s | 534,458–634,144 msgs/s | **4.20×** | 2177.1 MiB/s |
| 4096 B | 64 | 431,992–492,562 msgs/s | 154,621–166,738 msgs/s | **2.87×** | 478,410–514,626 msgs/s | 122,879–159,463 msgs/s | **3.31×** | 1828.6 MiB/s |
| 4096 B | 256 | 371,718–693,233 msgs/s | 206,282–260,537 msgs/s | **2.18×** | 522,192–777,701 msgs/s | 139,727–256,548 msgs/s | **3.35×** | 2100.5 MiB/s |
| 4096 B | 1024 | 516,624–652,680 msgs/s | 286,678–354,035 msgs/s | **1.66×** | 445,640–550,132 msgs/s | 245,604–329,592 msgs/s | **1.89×** | 2246.5 MiB/s |

### 4B. `Queue` Single-Reader vs 4 Competing Readers + Explicit Ack (Memory, TCP Loopback)

NATS JetStream rejects `ack_policy: "none"` on `workqueue` retention streams (`err_code 10098: "workqueue stream requires explicit ack"`), so the 1-reader baseline includes **both** NATS JetStream `Limits` (`ack_policy=none`, matching `rvisor` `single_reader=true` no-ack) and NATS JetStream `WorkQueue` (`ack_policy=explicit`, matching `rvisor` 1-reader explicit-ack). Each trial puts `16,384` msgs (`64 B`) or `8,192` msgs (`1 KiB`) and drains all batches across 1 or 4 consumer connections; `e2e` is `total_msgs / (t_put + t_consume)`.

| Payload | Batch | Mode & System | E2E Throughput (min–max) | Put (min–max) | Consume (+Ack) (min–max) | Consume batch p50 / p99 |
|---:|---:|---|---:|---:|---:|---:|
| 64 B | 64 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 309,439–350,127 msgs/s | 710,538–761,651 msgs/s | 548,163–648,017 msgs/s | 79.6–106.4 µs / 131.3–189.5 µs |
| 64 B | 64 | 1-reader: `rvisor` (multi-reader + explicit ack) | 204,672–247,414 msgs/s | 632,190–793,454 msgs/s | 302,658–359,519 msgs/s | 158.1–184.5 µs / 241.7–304.1 µs |
| 64 B | 64 | 1-reader: NATS JS Limits (`ack_policy=none`) | 160,036–174,251 msgs/s | 307,447–342,751 msgs/s | 333,781–354,451 msgs/s | 178.7–190.2 µs / 252.0–367.3 µs |
| 64 B | 64 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 95,550–107,159 msgs/s | 267,841–317,668 msgs/s | 148,542–161,709 msgs/s | 373.2–399.7 µs / 904.6–1009.0 µs |
| 64 B | 64 | 4-readers: `rvisor` (competing + explicit ack) | 425,607–441,114 msgs/s | 756,154–787,314 msgs/s | 958,484–1,009,559 msgs/s | 177.8–198.2 µs / 3319.3–4151.3 µs |
| 64 B | 64 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 140,378–151,488 msgs/s | 285,522–308,308 msgs/s | 266,813–308,289 msgs/s | 762.7–855.4 µs / 1792.2–1985.3 µs |
| 64 B | 256 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 987,288–1,003,036 msgs/s | 2,750,794–2,957,025 msgs/s | 1,517,922–1,570,065 msgs/s | 91.3–96.8 µs / 183.0–195.8 µs |
| 64 B | 256 | 1-reader: `rvisor` (multi-reader + explicit ack) | 717,842–733,830 msgs/s | 2,808,009–2,919,500 msgs/s | 964,376–980,211 msgs/s | 186.2–199.0 µs / 259.5–339.8 µs |
| 64 B | 256 | 1-reader: NATS JS Limits (`ack_policy=none`) | 304,877–334,438 msgs/s | 549,299–586,832 msgs/s | 685,164–777,588 msgs/s | 304.9–346.3 µs / 439.5–673.2 µs |
| 64 B | 256 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 201,556–212,614 msgs/s | 559,696–574,226 msgs/s | 314,989–338,074 msgs/s | 688.4–734.8 µs / 1294.1–1568.3 µs |
| 64 B | 256 | 4-readers: `rvisor` (competing + explicit ack) | 1,065,266–1,160,926 msgs/s | 2,758,812–2,979,086 msgs/s | 1,729,040–1,939,662 msgs/s | 227.2–325.8 µs / 4010.4–4458.4 µs |
| 64 B | 256 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 206,742–237,221 msgs/s | 555,015–573,061 msgs/s | 329,469–404,781 msgs/s | 2212.2–2938.7 µs / 4440.2–4924.3 µs |
| 1024 B | 64 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 233,137–291,311 msgs/s | 512,062–558,353 msgs/s | 423,734–609,095 msgs/s | 97.2–107.3 µs / 145.6–214.2 µs |
| 1024 B | 64 | 1-reader: `rvisor` (multi-reader + explicit ack) | 197,816–212,197 msgs/s | 639,476–678,369 msgs/s | 286,416–313,423 msgs/s | 178.9–200.4 µs / 240.5–314.5 µs |
| 1024 B | 64 | 1-reader: NATS JS Limits (`ack_policy=none`) | 112,495–115,127 msgs/s | 210,105–220,607 msgs/s | 235,046–247,973 msgs/s | 244.9–264.0 µs / 332.0–558.2 µs |
| 1024 B | 64 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 82,982–88,201 msgs/s | 218,657–236,435 msgs/s | 133,737–143,235 msgs/s | 423.8–455.1 µs / 689.4–997.0 µs |
| 1024 B | 64 | 4-readers: `rvisor` (competing + explicit ack) | 334,108–377,332 msgs/s | 619,150–650,544 msgs/s | 725,727–898,463 msgs/s | 200.7–293.3 µs / 1488.3–2228.3 µs |
| 1024 B | 64 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 113,422–123,638 msgs/s | 206,913–221,800 msgs/s | 251,025–279,361 msgs/s | 782.3–889.7 µs / 2168.4–2191.7 µs |
| 1024 B | 256 | 1-reader: `rvisor` (`single_reader=true`, no-ack) | 524,258–557,867 msgs/s | 1,462,080–1,909,084 msgs/s | 786,641–817,327 msgs/s | 139.9–164.0 µs / 225.3–484.7 µs |
| 1024 B | 256 | 1-reader: `rvisor` (multi-reader + explicit ack) | 463,587–668,845 msgs/s | 1,918,804–2,146,260 msgs/s | 611,271–971,639 msgs/s | 222.4–256.2 µs / 385.4–530.4 µs |
| 1024 B | 256 | 1-reader: NATS JS Limits (`ack_policy=none`) | 200,098–209,421 msgs/s | 352,391–373,998 msgs/s | 463,005–513,861 msgs/s | 435.4–499.8 µs / 577.5–1034.2 µs |
| 1024 B | 256 | 1-reader: NATS JS WorkQueue (`ack_policy=explicit`) | 145,823–176,281 msgs/s | 308,356–445,654 msgs/s | 264,451–291,640 msgs/s | 798.0–880.1 µs / 1279.9–1480.4 µs |
| 1024 B | 256 | 4-readers: `rvisor` (competing + explicit ack) | 582,815–642,472 msgs/s | 1,705,368–1,817,877 msgs/s | 884,761–1,030,816 msgs/s | 347.1–533.6 µs / 5260.6–5513.8 µs |
| 1024 B | 256 | 4-readers: NATS JS WorkQueue (competing + `+ACK`) | 158,920–179,107 msgs/s | 297,735–373,720 msgs/s | 289,097–343,945 msgs/s | 2826.7–3457.8 µs / 4036.0–4792.0 µs |

## Analysis: Where `rvisor-infra-data` Wins vs. Where Valkey / NATS Beats It

### Where `rvisor-infra-data` Wins Decisively (Outside 3-Run Spread)

1. **Multi-connection in-memory `Dict` & `Counter` (`16c`, `P=1` / `P=16` / `B=64`):** `rvisor`'s multi-threaded per-connection architecture with per-object `RwLock` scales across cores while single-threaded Valkey 7.2 saturates one CPU core:
   - `DictGet (64 B, 16c, B=64)`: **8.05–8.37M keys/s** vs Valkey `MGET` **1.87–1.90M keys/s** (**4.38×**), with **4.4× lower batch p50** (`118–121 µs` vs `524–536 µs`).
   - `DictPut`/`DictGet (64 B, 16c, P=1)`: **143–151k ops/s** (`p50 ~107 µs`) vs Valkey **32–35k ops/s** (`p50 ~455–507 µs`, **4.4×–4.6×**).
   - `CounterAdd (16c, P=16, mem)`: **2.16–2.95M ops/s** vs Valkey `INCRBY` **430–500k ops/s** (**4.94×**).
   - `BoundedCounter (16c, P=1, mem)`: **145–372k ops/s** vs Valkey Lua `EVAL` **29–31k ops/s** (**6.5× median**; native Rust bounds check vs Lua VM).
2. **Single-connection latency & pipelining (`1c P=1`, `1c P=64`, `1c B=64`):** Compact binary `RVDT` framing consistently edges out text `RESP2` on 1-connection RTT (`72–77 µs` vs `77–90 µs`) and pipelined throughput (`1 KiB SET 1c P=64`: **486–582k** vs **286–304k ops/s**, **1.91×**).
3. **In-memory & WAL-buffered `Lock` (`16c`, disjoint keys):** **48.0–88.7k cycles/s** (`InMemory` log) and **38.6–55.9k cycles/s** (`WAL buffered`) vs Valkey `appendonly=no` **10.4–10.8k cycles/s** (**3.65×–4.66× median**).
4. **Bounded in-memory log (`Ring` vs NATS JetStream Memory) across all 12 `payload × batch` cells:** **2.1×–6.1× faster** on append (**5.74–5.94M msgs/s** at `64 B, B=1024` vs **875–965k msgs/s**; up to **20.8M msgs/s** with `pipe=8`) and **1.7×–5.1× faster** on fetch (**7.16–7.31M msgs/s** at `64 B, B=1024`; **2.0–2.55 GiB/s** at `4 KiB`).
5. **Strict `fdatasync` durable log (`Ring` `WAL fdatasync` vs NATS JetStream File `sync_interval=always`):** **40×–736× faster** (`64 B, B=1024`: **439–664k msgs/s** vs **780–883 msgs/s**; `4 KiB, B=1024`: **37.5–65.1k msgs/s** vs **500–933 msgs/s**) because native batched `RingAppend` commits an entire batch in one WAL record + one `fdatasync`, whereas NATS JetStream `sync_interval: always` calls `fsync` per individual `PUB`.
6. **`Queue` single-reader & 4 competing consumers (`64 B` & `1 KiB`, `B=64` & `B=256`):** **2.0×–5.4× faster end-to-end** than NATS JetStream across every tested configuration. At `64 B, B=256`, `rvisor` 1-reader `single_reader=true` reaches **987k–1.00M msgs/s e2e** (**3.04×** NATS JS Limits no-ack, **4.76×** NATS JS WorkQueue 1-reader explicit), and 4 competing consumers + explicit ack reaches **1.07–1.16M msgs/s e2e** (consume+ack **1.73–1.94M msgs/s**) vs NATS JS WorkQueue 4-readers **207–237k msgs/s e2e** (**5.35×**).

### Where Valkey 7.2 or NATS 2.10 Beats `rvisor-infra-data` (Concrete Hill-Climbing Targets)

1. **Pipelined durable mutations — Valkey `INCRBY (16c, P=16, appendfsync=always)` beats `rvisor` by 22.6× (Target #1, Highest Leverage):**
   - Valkey achieves **100,882–129,002 ops/s** (`wave p50 = 1.67–2.19 ms`), while `rvisor` achieves **3,286–5,486 ops/s** (`wave p50 = 41.96–47.99 ms`).
   - **Root cause (`crates/rvisor-infra-data/src/server.rs` & `src/service.rs`):** Each pipelined `FLAG_DURABLE` frame blocks the connection thread on `LocalWalDataLog::wait_synced` before reading the next buffered frame, causing 16 sequential `fdatasync` stalls per wave. Valkey executes all 16 pipelined commands in memory and flushes AOF with one `fsync` in `beforeSleep`.
   - **Hill-climb:** Support deferred sync barriers in `handle_connection`: when `reader.buffer()` already contains more frames, enqueue WAL bytes without waiting and issue a single `wait_synced(max_log_idx)` right before `writer.flush()`.
2. **Concurrent unpipelined durable writes (`16c, P=1`) — Valkey `appendfsync=always` beats `rvisor` `WAL fdatasync` by 1.2×–1.8× (Target #2):**
   - `DictPut (64 B, 16c, P=1)`: Valkey **8,279–9,390 ops/s** (`p50 1.58–1.71 ms`) vs `rvisor` **5,659–6,024 ops/s** (`p50 2.64–2.77 ms`, `0.72×`).
   - `DictPut/MSET (64 B, 16c, B=64)`: Valkey **407–489k keys/s** (`p50 1.78–2.27 ms`) vs `rvisor` **167–337k keys/s** (`p50 2.92–3.04 ms`, `0.70×`).
   - `CounterAdd (16c, P=1)`: Valkey **8,718–9,357 ops/s** (`p50 1.54–1.65 ms`) vs `rvisor` **4,880–5,627 ops/s** (`p50 2.85–2.97 ms`, `0.55×`).
   - `Lock (16c, WAL fdatasync)`: Valkey **3,173–3,400 cycles/s** (`p50 4.48–4.73 ms`) vs `rvisor` **2,164–2,954 cycles/s** (`p50 5.37–6.97 ms`, `0.85×`).
   - **Root cause (`crates/rvisor-infra-data/src/log.rs`):** `GroupCommitHandle` wakes immediately when the first writer enqueues, so the remaining 15 threads arrive while that `fdatasync` is already in flight and pay **~2× `fdatasync` latency** (~2.8 ms vs ~1.5 ms for Valkey's single `epoll` tick + `beforeSleep` `fsync`).
   - **Hill-climb:** Add a short adaptive coalescing delay (e.g., `50–150 µs` when concurrent writers are active) or leader-follower batching so concurrent writers coalesce into 1 `fdatasync` per wave instead of 2.
3. **Large-payload buffered WAL (`4 KiB, B=256/1024`) — NATS JetStream File (`sync_interval=2m`) beats `rvisor` `WAL buffered` by 1.3×–1.7× (Target #3):**
   - `4 KiB, B=1024`: NATS JS File **176.9–201.7k msgs/s (691–788 MiB/s)** vs `rvisor` `WAL buffered` **110.5–122.1k msgs/s (432–477 MiB/s, `0.60×`)**.
   - `4 KiB, B=256`: NATS JS File **98.5–166.0k msgs/s** vs `rvisor` `WAL buffered` **95.1–129.3k msgs/s (`0.77×`)**.
   - **Root cause (`crates/rvisor-infra-data/src/util.rs` & `src/log.rs`):** `rvisor` computes byte-at-a-time pure-Rust CRC32C (~500 MiB/s ceiling) AND clones every multi-megabyte WAL record into `WalState::entries: BTreeMap<u64, DataLogEntry>` in RAM on top of writing to the WAL file, whereas NATS JetStream uses hardware SSE4.2 CRC32C and avoids duplicating file-backed entries in a RAM map.
   - **Hill-climb:** Upgrade `crc32c_update` to pure-Rust slicing-by-8 / slicing-by-16 lookup tables (still `#![forbid(unsafe_code)]`, ~4–6× faster) and stop retaining duplicate full payload buffers in `WalState::entries` when disk WAL is enabled.
4. **Large-payload stop-and-wait framing (`1 KiB B=1024`, `4 KiB B=256/1024`) — non-persistent NATS Core `PUB+SUB` beats 1-batch/RTT `rvisor` Ring by 1.2×–1.6× (Target #4):**
   - `4 KiB, B=1024`: NATS Core **602.6–997.2k msgs/s (2.35–3.90 GiB/s)** vs `rvisor` Ring mem **416.6–463.8k msgs/s (1.63–1.81 GiB/s, `0.63×`)**. (Against bounded NATS JetStream Memory, `rvisor` still leads **2.44×**.)
   - **Root cause (`crates/rvisor-infra-data/src/server.rs` & `src/ring.rs`):** Retaining the shared `Arc<Vec<u8>>` inside the Ring prevents `req_payload` buffer recycling, forcing fresh 1–4 MiB allocations + `Vec::resize(len, 0)` zero-fill on every batch.
   - **Hill-climb:** Recycle evicted `Arc<Vec<u8>>` buffers (via `Arc::try_unwrap`) through a small bounded slab pool to eliminate 4 MiB allocation + zero-fill page faults.
5. **Multi-writer `Dict` p99 tail latency (`16c, B=64, mem`) — Valkey has tighter p99 despite lower throughput (Target #5):**
   - `DictPut (64 B, 16c, B=64, mem)`: `rvisor` beats Valkey on throughput (**2.42–2.62M** vs **1.74–1.82M keys/s**, **1.38×**) and median latency (`144–151 µs` vs `547–572 µs`), but `rvisor`'s batch **p99 is 1,666–1,858 µs** vs Valkey's **722–745 µs** due to 16 writers contending on a single `RwLock<DictInner>`.
   - **Hill-climb:** Stripe `DictObject` across 16–64 hash-sharded `RwLock` buckets for single-key/non-tx batch ops to cut multi-writer tail latency while preserving 8.2M+ keys/s read scaling.

## Not Measured on This Host

The following cannot be verified on this virtualized x86_64 WSL2 guest and remain explicitly unmeasured:

- **Bare-metal Linux NVMe `fdatasync` latency & IOPS:** All `WAL fdatasync`, Valkey `appendfsync=always`, and NATS JetStream `sync_interval=always` runs executed on WSL2 virtualized VHDX storage (~1.1–1.6 ms per `fdatasync`, with occasional 10–100+ ms host flush stalls visible in p99). Dedicated bare-metal NVMe (e.g., 50–150 µs `fdatasync`) will shift durable ops/s and group-commit crossover points significantly.
- **Multi-host / cross-AZ network transport:** All measurements used TCP loopback (`127.0.0.1`) with ~70–80 µs single-RTT loopback overhead; real NIC, kernel TCP/TLS, and cross-AZ RTTs (0.3–1.5 ms) were not measured.
- **`arm64` hardware:** Measured only on x86_64 (AMD Ryzen 9 9950X3D); `arm64` (128-byte cache lines / Graviton / Apple Silicon Linux VM) was not tested.
- **Multi-node replicated clusters:** Single-node local WAL durability was compared against single-node Valkey AOF and single-node NATS JetStream R1; 3-node Raft quorum replication (`rvisor` vs Valkey replication/Cluster vs NATS JetStream R3) was not measured.
- **High-fanout connection scaling (>16 connections):** Concurrent tests ran at 1, 4, and 16 client connections; hundreds-to-thousands of concurrent connections (where thread-per-connection vs event-loop memory/scheduling trade-offs emerge) were not measured.

## Raw Output (3 Back-to-Back Release Runs)

### Run 1

```text
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/4986c3256271d585/out/comparator_bench-4986c3256271d585)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              13249 ops/s     op p50=   72.2us  p99=   117.2us
  valkey SET      (64B, 1c, P=1, mem)                              12329 ops/s     op p50=   77.3us  p99=   124.8us
  rvisor DictGet  (64B, 1c, P=1, mem)                              13378 ops/s     op p50=   71.7us  p99=   117.1us
  valkey GET      (64B, 1c, P=1, mem)                              11949 ops/s     op p50=   81.0us  p99=   136.6us
  rvisor DictPut  (64B, 1c, P=64, mem)                            679417 ops/s     wave p50=   91.4us  p99=   154.2us
  valkey SET      (64B, 1c, P=64, mem)                            611669 ops/s     wave p50=  100.8us  p99=   152.9us
  rvisor DictGet  (64B, 1c, P=64, mem)                            723957 ops/s     wave p50=   84.3us  p99=   132.5us
  valkey GET      (64B, 1c, P=64, mem)                            640769 ops/s     wave p50=   94.7us  p99=   161.0us
  rvisor DictPut  (64B, 16c, P=1, mem)                            147736 ops/s     op p50=  106.1us  p99=   158.2us
  valkey SET      (64B, 16c, P=1, mem)                             33856 ops/s     op p50=  460.7us  p99=   593.8us
  rvisor DictGet  (64B, 16c, P=1, mem)                            150614 ops/s     op p50=  107.6us  p99=   165.5us
  valkey GET      (64B, 16c, P=1, mem)                             31926 ops/s     op p50=  506.8us  p99=   606.0us
  rvisor DictPut  (64B, 16c, P=16, mem)                           927234 ops/s     wave p50=  255.2us  p99=   583.2us
  valkey SET      (64B, 16c, P=16, mem)                           453148 ops/s     wave p50=  552.5us  p99=   706.7us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2100618 ops/s     wave p50=  116.9us  p99=   182.3us
  valkey GET      (64B, 16c, P=16, mem)                           450152 ops/s     wave p50=  560.0us  p99=   660.6us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12432 ops/s     op p50=   76.4us  p99=   136.8us
  valkey SET      (1024B, 1c, P=1, mem)                            10668 ops/s     op p50=   89.7us  p99=   150.7us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            13924 ops/s     op p50=   80.7us  p99=   156.7us
  valkey GET      (1024B, 1c, P=1, mem)                             7816 ops/s     op p50=  118.9us  p99=   297.5us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          486208 ops/s     wave p50=  122.9us  p99=   260.6us
  valkey SET      (1024B, 1c, P=64, mem)                          285708 ops/s     wave p50=  223.4us  p99=   308.6us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          578857 ops/s     wave p50=  102.3us  p99=   206.3us
  valkey GET      (1024B, 1c, P=64, mem)                          511429 ops/s     wave p50=  117.0us  p99=   221.0us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          148997 ops/s     op p50=  109.6us  p99=   169.1us
  valkey SET      (1024B, 16c, P=1, mem)                           33879 ops/s     op p50=  460.8us  p99=   582.7us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          149501 ops/s     op p50=  107.6us  p99=   163.0us
  valkey GET      (1024B, 16c, P=1, mem)                           33590 ops/s     op p50=  465.5us  p99=   560.6us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         962300 ops/s     wave p50=  244.7us  p99=   549.9us
  valkey SET      (1024B, 16c, P=16, mem)                         470784 ops/s     wave p50=  532.2us  p99=   656.3us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2046266 ops/s     wave p50=  119.4us  p99=   176.1us
  valkey GET      (1024B, 16c, P=16, mem)                         432450 ops/s     wave p50=  579.2us  p99=   752.8us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                            660944 keys/s    batch p50=   90.3us  p99=   181.6us
  valkey MSET     (64B, 1c, B=64, mem)                            683414 keys/s    batch p50=   91.9us  p99=   173.4us
  rvisor DictGet  (64B, 1c, B=64, mem)                            739543 keys/s    batch p50=   82.4us  p99=   139.2us
  valkey MGET     (64B, 1c, B=64, mem)                            695907 keys/s    batch p50=   87.6us  p99=   146.5us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2615009 keys/s    batch p50=  143.9us  p99=  1666.1us
  valkey MSET     (64B, 16c, B=64, mem)                          1823477 keys/s    batch p50=  546.7us  p99=   745.0us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8227011 keys/s    batch p50=  119.6us  p99=   175.5us
  valkey MGET     (64B, 16c, B=64, mem)                          1897884 keys/s    batch p50=  525.6us  p99=   670.7us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          602070 keys/s    batch p50=  100.4us  p99=   183.8us
  valkey MSET     (1024B, 1c, B=64, mem)                          565696 keys/s    batch p50=  107.3us  p99=   161.8us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          637456 keys/s    batch p50=   94.6us  p99=   158.9us
  valkey MGET     (1024B, 1c, B=64, mem)                          599882 keys/s    batch p50=   99.9us  p99=   180.7us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2078734 keys/s    batch p50=  239.9us  p99=  1921.6us
  valkey MSET     (1024B, 16c, B=64, mem)                        1262892 keys/s    batch p50=  776.3us  p99=  1219.0us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        5498268 keys/s    batch p50=  176.9us  p99=   269.8us
  valkey MGET     (1024B, 16c, B=64, mem)                        1344007 keys/s    batch p50=  711.2us  p99=  1373.0us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    13243 ops/s     op p50=   72.0us  p99=   132.0us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     11573 ops/s     op p50=   83.3us  p99=   147.0us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      859 ops/s     op p50= 1163.6us  p99=  1403.5us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    12028 ops/s     op p50=   80.4us  p99=   143.5us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 859 ops/s     op p50= 1146.7us  p99=  1429.5us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  144220 ops/s     op p50=  108.6us  p99=   173.6us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    86806 ops/s     op p50=  136.3us  p99=   560.2us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    6024 ops/s     op p50= 2640.2us  p99=  3251.6us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   33387 ops/s     op p50=  454.0us  p99=   867.7us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               9390 ops/s     op p50= 1577.7us  p99=  2866.4us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 166986 keys/s    batch p50= 2916.4us  p99= 98170.6us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            488527 keys/s    batch p50= 1781.0us  p99=  4575.4us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 13097 ops/s     op p50=   73.0us  p99=   123.0us
  valkey INCRBY     (1c, P=1, mem)                                 11976 ops/s     op p50=   79.8us  p99=   128.6us
  rvisor CounterAdd (1c, P=64, mem)                               757608 ops/s     wave p50=   81.3us  p99=   125.7us
  valkey INCRBY     (1c, P=64, mem)                               650838 ops/s     wave p50=   95.6us  p99=   138.2us
  rvisor CounterAdd (16c, P=1, mem)                               155716 ops/s     op p50=  104.4us  p99=   156.5us
  valkey INCRBY     (16c, P=1, mem)                                31677 ops/s     op p50=  507.8us  p99=   721.3us
  rvisor CounterAdd (16c, P=16, mem)                             2345795 ops/s     wave p50=  107.3us  p99=   216.1us
  valkey INCRBY     (16c, P=16, mem)                              475085 ops/s     wave p50=  527.6us  p99=   681.4us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         766 ops/s     op p50= 1300.2us  p99=  1739.7us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    796 ops/s     op p50= 1148.0us  p99=  2185.2us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                       5009 ops/s     op p50= 2966.4us  p99=  6926.6us
  valkey INCRBY     (16c, P=1, appendfsync=always)                  9077 ops/s     op p50= 1596.5us  p99=  2974.1us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                      5486 ops/s     wave p50=45012.8us  p99= 51545.2us
  valkey INCRBY     (16c, P=16, appendfsync=always)               100882 ops/s     wave p50= 2191.4us  p99=  4181.8us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             11832 ops/s     op p50=   83.6us  p99=   141.8us
  valkey Lua EVAL bound (1c, P=1, mem)                             10025 ops/s     op p50=   93.8us  p99=   165.1us
  rvisor BoundedCounter (16c, P=1, mem)                           200583 ops/s     op p50=   38.1us  p99=   176.8us
  valkey Lua EVAL bound (16c, P=1, mem)                            30816 ops/s     op p50=  495.7us  p99=   734.0us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4259 cycles/s  cycle p50=  228.6us  p99=   367.5us
  rvisor Lock (1c, WAL buffered)                                    4159 cycles/s  cycle p50=  233.8us  p99=   350.9us
  rvisor Lock (1c, WAL fdatasync)                                    397 cycles/s  cycle p50= 2464.6us  p99=  2882.5us
  valkey Lock (1c, appendonly=no)                                   3779 cycles/s  cycle p50=  258.9us  p99=   391.4us
  valkey Lock (1c, appendfsync=always)                               312 cycles/s  cycle p50= 2496.2us  p99=  4343.5us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  48006 cycles/s  cycle p50=  331.1us  p99=   478.8us
  rvisor Lock (16c, WAL buffered)                                  39102 cycles/s  cycle p50=  379.0us  p99=   727.2us
  rvisor Lock (16c, WAL fdatasync)                                  2954 cycles/s  cycle p50= 5374.0us  p99=  6353.1us
  valkey Lock (16c, appendonly=no)                                 10796 cycles/s  cycle p50= 1454.2us  p99=  1670.3us
  valkey Lock (16c, appendfsync=always)                             3377 cycles/s  cycle p50= 4566.9us  p99=  6550.4us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        709418 msgs/s (   43.3 MiB/s)  batch p50=   86.2us  p99=   145.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                 485097 msgs/s (   29.6 MiB/s)  batch p50=  130.9us  p99=   223.5us
  nats JS Memory pub  (bounded stream, pipelined)                 319424 msgs/s (   19.5 MiB/s)  batch p50=  182.3us  p99=   726.6us
  rvisor Ring append  (WAL buffered, durable=true)                593573 msgs/s (   36.2 MiB/s)  batch p50=  104.0us  p99=   169.6us
  nats JS File pub    (default sync=2m, buffered)                 218855 msgs/s (   13.4 MiB/s)  batch p50=  276.4us  p99=   713.1us
  rvisor Ring append  (WAL fdatasync, durable=true)                52963 msgs/s (    3.2 MiB/s)  batch p50= 1192.8us  p99=  1369.4us
  nats JS File pub    (sync_interval=always fsync)                  1008 msgs/s (    0.1 MiB/s)  batch p50=64195.3us  p99= 65133.4us
  rvisor Ring fetch   (mem, durable=false)                        795413 msgs/s (   48.5 MiB/s)  batch p50=   76.1us  p99=   114.1us
  nats JS Memory pull (ack_policy=none)                           336519 msgs/s (   20.5 MiB/s)  batch p50=  183.4us  p99=   290.2us
  rvisor Ring fetch   (WAL buffered)                              763809 msgs/s (   46.6 MiB/s)  batch p50=   80.7us  p99=   113.8us
  nats JS File pull   (default sync=2m)                           310791 msgs/s (   19.0 MiB/s)  batch p50=  199.1us  p99=   358.4us
  rvisor Ring fetch   (WAL fdatasync)                             721129 msgs/s (   44.0 MiB/s)  batch p50=   81.0us  p99=   144.2us
  nats JS File pull   (sync_interval=always)                      246279 msgs/s (   15.0 MiB/s)  batch p50=  204.6us  p99=   205.8us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2628886 msgs/s (  160.5 MiB/s)  batch p50=   89.2us  p99=   167.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1501434 msgs/s (   91.6 MiB/s)  batch p50=  164.2us  p99=   285.1us
  nats JS Memory pub  (bounded stream, pipelined)                 598002 msgs/s (   36.5 MiB/s)  batch p50=  375.8us  p99=   995.0us
  rvisor Ring append  (WAL buffered, durable=true)               1857721 msgs/s (  113.4 MiB/s)  batch p50=  127.4us  p99=   264.2us
  nats JS File pub    (default sync=2m, buffered)                 369786 msgs/s (   22.6 MiB/s)  batch p50=  636.7us  p99=  1250.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               171107 msgs/s (   10.4 MiB/s)  batch p50= 1501.6us  p99=  1766.5us
  nats JS File pub    (sync_interval=always fsync)                   884 msgs/s (    0.1 MiB/s)  batch p50=272611.7us  p99=272611.7us
  rvisor Ring fetch   (mem, durable=false)                       2817914 msgs/s (  172.0 MiB/s)  batch p50=   85.7us  p99=   129.7us
  nats JS Memory pull (ack_policy=none)                           776005 msgs/s (   47.4 MiB/s)  batch p50=  316.0us  p99=   450.1us
  rvisor Ring fetch   (WAL buffered)                             2895803 msgs/s (  176.7 MiB/s)  batch p50=   82.7us  p99=   125.1us
  nats JS File pull   (default sync=2m)                           674636 msgs/s (   41.2 MiB/s)  batch p50=  343.8us  p99=   958.7us
  rvisor Ring fetch   (WAL fdatasync)                            2781775 msgs/s (  169.8 MiB/s)  batch p50=   86.4us  p99=   114.4us
  nats JS File pull   (sync_interval=always)                      665182 msgs/s (   40.6 MiB/s)  batch p50=  330.4us  p99=   330.4us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5935201 msgs/s (  362.3 MiB/s)  batch p50=  137.3us  p99=   433.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                2710433 msgs/s (  165.4 MiB/s)  batch p50=  333.2us  p99=   783.5us
  nats JS Memory pub  (bounded stream, pipelined)                 875437 msgs/s (   53.4 MiB/s)  batch p50=  927.3us  p99=  1747.8us
  rvisor Ring append  (WAL buffered, durable=true)               3477885 msgs/s (  212.3 MiB/s)  batch p50=  238.8us  p99=   486.9us
  nats JS File pub    (default sync=2m, buffered)                 453944 msgs/s (   27.7 MiB/s)  batch p50= 2026.2us  p99=  2729.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               611958 msgs/s (   37.4 MiB/s)  batch p50= 1575.3us  p99=  2805.5us
  nats JS File pub    (sync_interval=always fsync)                   780 msgs/s (    0.0 MiB/s)  batch p50=1312449.8us  p99=1312449.8us
  rvisor Ring fetch   (mem, durable=false)                       7308908 msgs/s (  446.1 MiB/s)  batch p50=  123.7us  p99=   168.6us
  nats JS Memory pull (ack_policy=none)                          1341260 msgs/s (   81.9 MiB/s)  batch p50=  589.4us  p99=  1593.6us
  rvisor Ring fetch   (WAL buffered)                             7007576 msgs/s (  427.7 MiB/s)  batch p50=  129.2us  p99=   177.8us
  nats JS File pull   (default sync=2m)                          1118120 msgs/s (   68.2 MiB/s)  batch p50=  747.6us  p99=  1322.7us
  rvisor Ring fetch   (WAL fdatasync)                            7570283 msgs/s (  462.1 MiB/s)  batch p50=  123.5us  p99=   173.5us
  nats JS File pull   (sync_interval=always)                      572602 msgs/s (   34.9 MiB/s)  batch p50= 1787.8us  p99=  1787.8us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        655233 msgs/s (  160.0 MiB/s)  batch p50=   91.9us  p99=   165.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 459446 msgs/s (  112.2 MiB/s)  batch p50=  139.8us  p99=   211.9us
  nats JS Memory pub  (bounded stream, pipelined)                 276495 msgs/s (   67.5 MiB/s)  batch p50=  205.6us  p99=   924.5us
  rvisor Ring append  (WAL buffered, durable=true)                436905 msgs/s (  106.7 MiB/s)  batch p50=  134.0us  p99=   265.5us
  nats JS File pub    (default sync=2m, buffered)                 200584 msgs/s (   49.0 MiB/s)  batch p50=  296.5us  p99=   860.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                42253 msgs/s (   10.3 MiB/s)  batch p50= 1497.3us  p99=  1663.2us
  nats JS File pub    (sync_interval=always fsync)                   780 msgs/s (    0.2 MiB/s)  batch p50=83038.5us  p99= 83442.9us
  rvisor Ring fetch   (mem, durable=false)                        727821 msgs/s (  177.7 MiB/s)  batch p50=   81.3us  p99=   129.9us
  nats JS Memory pull (ack_policy=none)                           242836 msgs/s (   59.3 MiB/s)  batch p50=  240.9us  p99=   517.5us
  rvisor Ring fetch   (WAL buffered)                              689321 msgs/s (  168.3 MiB/s)  batch p50=   86.4us  p99=   152.8us
  nats JS File pull   (default sync=2m)                           237967 msgs/s (   58.1 MiB/s)  batch p50=  244.4us  p99=   501.3us
  rvisor Ring fetch   (WAL fdatasync)                             675963 msgs/s (  165.0 MiB/s)  batch p50=   91.2us  p99=   112.7us
  nats JS File pull   (sync_interval=always)                      181265 msgs/s (   44.3 MiB/s)  batch p50=  280.1us  p99=   344.2us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1931769 msgs/s (  471.6 MiB/s)  batch p50=  124.7us  p99=   266.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                1233123 msgs/s (  301.1 MiB/s)  batch p50=  194.1us  p99=   352.2us
  nats JS Memory pub  (bounded stream, pipelined)                 459568 msgs/s (  112.2 MiB/s)  batch p50=  483.8us  p99=  1540.7us
  rvisor Ring append  (WAL buffered, durable=true)                910721 msgs/s (  222.3 MiB/s)  batch p50=  252.7us  p99=   530.7us
  nats JS File pub    (default sync=2m, buffered)                 292191 msgs/s (   71.3 MiB/s)  batch p50=  792.5us  p99=  1591.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               153769 msgs/s (   37.5 MiB/s)  batch p50= 1512.4us  p99=  2312.2us
  nats JS File pub    (sync_interval=always fsync)                   999 msgs/s (    0.2 MiB/s)  batch p50=254755.4us  p99=254755.4us
  rvisor Ring fetch   (mem, durable=false)                       2291837 msgs/s (  559.5 MiB/s)  batch p50=  101.8us  p99=   156.3us
  nats JS Memory pull (ack_policy=none)                           551550 msgs/s (  134.7 MiB/s)  batch p50=  450.1us  p99=   866.1us
  rvisor Ring fetch   (WAL buffered)                             2184578 msgs/s (  533.3 MiB/s)  batch p50=  109.2us  p99=   150.8us
  nats JS File pull   (default sync=2m)                           483516 msgs/s (  118.0 MiB/s)  batch p50=  425.8us  p99=  1367.1us
  rvisor Ring fetch   (WAL fdatasync)                            2220746 msgs/s (  542.2 MiB/s)  batch p50=  107.7us  p99=   133.8us
  nats JS File pull   (sync_interval=always)                      235073 msgs/s (   57.4 MiB/s)  batch p50=  444.1us  p99=   444.1us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4043411 msgs/s (  987.2 MiB/s)  batch p50=  219.7us  p99=   486.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                2504859 msgs/s (  611.5 MiB/s)  batch p50=  361.0us  p99=   565.5us
  nats JS Memory pub  (bounded stream, pipelined)                 899929 msgs/s (  219.7 MiB/s)  batch p50=  865.9us  p99=  1996.7us
  rvisor Ring append  (WAL buffered, durable=true)               1460572 msgs/s (  356.6 MiB/s)  batch p50=  653.9us  p99=   968.6us
  nats JS File pub    (default sync=2m, buffered)                 446267 msgs/s (  109.0 MiB/s)  batch p50= 2132.6us  p99=  2744.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               476074 msgs/s (  116.2 MiB/s)  batch p50= 1877.3us  p99=  2994.1us
  nats JS File pub    (sync_interval=always fsync)                   926 msgs/s (    0.2 MiB/s)  batch p50=1106237.8us  p99=1106237.8us
  rvisor Ring fetch   (mem, durable=false)                       5700613 msgs/s ( 1391.8 MiB/s)  batch p50=  161.1us  p99=   185.0us
  nats JS Memory pull (ack_policy=none)                          1246167 msgs/s (  304.2 MiB/s)  batch p50=  726.3us  p99=  1250.8us
  rvisor Ring fetch   (WAL buffered)                             6113729 msgs/s ( 1492.6 MiB/s)  batch p50=  142.2us  p99=   188.8us
  nats JS File pull   (default sync=2m)                           882890 msgs/s (  215.5 MiB/s)  batch p50=  812.2us  p99=  1678.1us
  rvisor Ring fetch   (WAL fdatasync)                            6006675 msgs/s ( 1466.5 MiB/s)  batch p50=  139.7us  p99=   264.8us
  nats JS File pull   (sync_interval=always)                      445669 msgs/s (  108.8 MiB/s)  batch p50= 2297.3us  p99=  2297.3us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        445121 msgs/s (  434.7 MiB/s)  batch p50=  134.3us  p99=   322.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 365234 msgs/s (  356.7 MiB/s)  batch p50=  176.4us  p99=   237.9us
  nats JS Memory pub  (bounded stream, pipelined)                 185377 msgs/s (  181.0 MiB/s)  batch p50=  315.1us  p99=  1075.0us
  rvisor Ring append  (WAL buffered, durable=true)                285277 msgs/s (  278.6 MiB/s)  batch p50=  216.2us  p99=   409.3us
  nats JS File pub    (default sync=2m, buffered)                 148003 msgs/s (  144.5 MiB/s)  batch p50=  397.5us  p99=  1142.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                35890 msgs/s (   35.0 MiB/s)  batch p50= 1667.9us  p99=  2688.8us
  nats JS File pub    (sync_interval=always fsync)                   796 msgs/s (    0.8 MiB/s)  batch p50=75760.2us  p99= 85770.3us
  rvisor Ring fetch   (mem, durable=false)                        590676 msgs/s (  576.8 MiB/s)  batch p50=  100.0us  p99=   182.7us
  nats JS Memory pull (ack_policy=none)                           215800 msgs/s (  210.7 MiB/s)  batch p50=  285.9us  p99=   557.5us
  rvisor Ring fetch   (WAL buffered)                              602369 msgs/s (  588.3 MiB/s)  batch p50=  100.1us  p99=   152.1us
  nats JS File pull   (default sync=2m)                           198019 msgs/s (  193.4 MiB/s)  batch p50=  271.7us  p99=  1125.3us
  rvisor Ring fetch   (WAL fdatasync)                             453949 msgs/s (  443.3 MiB/s)  batch p50=  124.8us  p99=   168.7us
  nats JS File pull   (sync_interval=always)                       90528 msgs/s (   88.4 MiB/s)  batch p50=  408.5us  p99=   735.8us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1033201 msgs/s ( 1009.0 MiB/s)  batch p50=  233.2us  p99=   478.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 788291 msgs/s (  769.8 MiB/s)  batch p50=  301.8us  p99=   724.5us
  nats JS Memory pub  (bounded stream, pipelined)                 243605 msgs/s (  237.9 MiB/s)  batch p50=  896.7us  p99=  2905.9us
  rvisor Ring append  (WAL buffered, durable=true)                335838 msgs/s (  328.0 MiB/s)  batch p50=  738.8us  p99=  1011.2us
  nats JS File pub    (default sync=2m, buffered)                 176309 msgs/s (  172.2 MiB/s)  batch p50= 1375.1us  p99=  2543.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                66201 msgs/s (   64.6 MiB/s)  batch p50= 2855.7us  p99=  7844.8us
  nats JS File pub    (sync_interval=always fsync)                   644 msgs/s (    0.6 MiB/s)  batch p50=390788.6us  p99=390788.6us
  rvisor Ring fetch   (mem, durable=false)                       1453534 msgs/s ( 1419.5 MiB/s)  batch p50=  157.6us  p99=   374.7us
  nats JS Memory pull (ack_policy=none)                           390218 msgs/s (  381.1 MiB/s)  batch p50=  607.6us  p99=  1528.1us
  rvisor Ring fetch   (WAL buffered)                             1013194 msgs/s (  989.4 MiB/s)  batch p50=  200.9us  p99=  1203.7us
  nats JS File pull   (default sync=2m)                           311335 msgs/s (  304.0 MiB/s)  batch p50=  578.8us  p99=  3096.9us
  rvisor Ring fetch   (WAL fdatasync)                            1444038 msgs/s ( 1410.2 MiB/s)  batch p50=  148.5us  p99=   437.1us
  nats JS File pull   (sync_interval=always)                      224702 msgs/s (  219.4 MiB/s)  batch p50=  556.6us  p99=   556.6us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1418208 msgs/s ( 1385.0 MiB/s)  batch p50=  627.5us  p99=  1148.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                1664073 msgs/s ( 1625.1 MiB/s)  batch p50=  548.1us  p99=   674.8us
  nats JS Memory pub  (bounded stream, pipelined)                 413829 msgs/s (  404.1 MiB/s)  batch p50= 2278.1us  p99=  3706.7us
  rvisor Ring append  (WAL buffered, durable=true)                404953 msgs/s (  395.5 MiB/s)  batch p50= 2409.9us  p99=  2797.3us
  nats JS File pub    (default sync=2m, buffered)                 298098 msgs/s (  291.1 MiB/s)  batch p50= 3150.7us  p99=  4081.6us
  rvisor Ring append  (WAL fdatasync, durable=true)               144927 msgs/s (  141.5 MiB/s)  batch p50= 6920.4us  p99= 10383.7us
  nats JS File pub    (sync_interval=always fsync)                   478 msgs/s (    0.5 MiB/s)  batch p50=2141227.7us  p99=2141227.7us
  rvisor Ring fetch   (mem, durable=false)                       2229383 msgs/s ( 2177.1 MiB/s)  batch p50=  366.9us  p99=   531.9us
  nats JS Memory pull (ack_policy=none)                           627123 msgs/s (  612.4 MiB/s)  batch p50= 1555.5us  p99=  2100.7us
  rvisor Ring fetch   (WAL buffered)                             1773741 msgs/s ( 1732.2 MiB/s)  batch p50=  494.7us  p99=   658.2us
  nats JS File pull   (default sync=2m)                           534458 msgs/s (  521.9 MiB/s)  batch p50= 1498.2us  p99=  3874.0us
  rvisor Ring fetch   (WAL fdatasync)                            1586874 msgs/s ( 1549.7 MiB/s)  batch p50=  548.7us  p99=  1154.2us
  nats JS File pull   (sync_interval=always)                      345614 msgs/s (  337.5 MiB/s)  batch p50= 2962.5us  p99=  2962.5us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        247394 msgs/s (  966.4 MiB/s)  batch p50=  245.5us  p99=   396.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                 241787 msgs/s (  944.5 MiB/s)  batch p50=  258.7us  p99=   335.3us
  nats JS Memory pub  (bounded stream, pipelined)                 117555 msgs/s (  459.2 MiB/s)  batch p50=  460.5us  p99=  1429.5us
  rvisor Ring append  (WAL buffered, durable=true)                139019 msgs/s (  543.0 MiB/s)  batch p50=  453.3us  p99=   894.1us
  nats JS File pub    (default sync=2m, buffered)                 110300 msgs/s (  430.9 MiB/s)  batch p50=  538.4us  p99=  1096.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                11578 msgs/s (   45.2 MiB/s)  batch p50= 3331.9us  p99= 14130.1us
  nats JS File pub    (sync_interval=always fsync)                   495 msgs/s (    1.9 MiB/s)  batch p50=111064.1us  p99=119946.0us
  rvisor Ring fetch   (mem, durable=false)                        431992 msgs/s ( 1687.5 MiB/s)  batch p50=  130.3us  p99=   313.6us
  nats JS Memory pull (ack_policy=none)                           154621 msgs/s (  604.0 MiB/s)  batch p50=  392.6us  p99=  1025.0us
  rvisor Ring fetch   (WAL buffered)                              478410 msgs/s ( 1868.8 MiB/s)  batch p50=  122.1us  p99=   229.8us
  nats JS File pull   (default sync=2m)                           146830 msgs/s (  573.6 MiB/s)  batch p50=  308.3us  p99=  1946.8us
  rvisor Ring fetch   (WAL fdatasync)                             412139 msgs/s ( 1609.9 MiB/s)  batch p50=  156.9us  p99=   209.6us
  nats JS File pull   (sync_interval=always)                      113099 msgs/s (  441.8 MiB/s)  batch p50=  466.2us  p99=   525.3us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        422804 msgs/s ( 1651.6 MiB/s)  batch p50=  561.6us  p99=   779.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 615163 msgs/s ( 2403.0 MiB/s)  batch p50=  392.9us  p99=   572.0us
  nats JS Memory pub  (bounded stream, pipelined)                 204351 msgs/s (  798.2 MiB/s)  batch p50=  960.4us  p99=  2531.1us
  rvisor Ring append  (WAL buffered, durable=true)                129281 msgs/s (  505.0 MiB/s)  batch p50= 1923.3us  p99=  2357.4us
  nats JS File pub    (default sync=2m, buffered)                 154802 msgs/s (  604.7 MiB/s)  batch p50= 1574.1us  p99=  2379.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                30969 msgs/s (  121.0 MiB/s)  batch p50= 7806.3us  p99= 12904.2us
  nats JS File pub    (sync_interval=always fsync)                   693 msgs/s (    2.7 MiB/s)  batch p50=365962.1us  p99=365962.1us
  rvisor Ring fetch   (mem, durable=false)                        537724 msgs/s ( 2100.5 MiB/s)  batch p50=  358.6us  p99=  1077.4us
  nats JS Memory pull (ack_policy=none)                           247229 msgs/s (  965.7 MiB/s)  batch p50= 1011.9us  p99=  2017.5us
  rvisor Ring fetch   (WAL buffered)                              522192 msgs/s ( 2039.8 MiB/s)  batch p50=  491.8us  p99=   714.8us
  nats JS File pull   (default sync=2m)                           185645 msgs/s (  725.2 MiB/s)  batch p50=  851.8us  p99=  6511.5us
  rvisor Ring fetch   (WAL fdatasync)                             428107 msgs/s ( 1672.3 MiB/s)  batch p50=  551.9us  p99=   855.5us
  nats JS File pull   (sync_interval=always)                      159513 msgs/s (  623.1 MiB/s)  batch p50= 1212.0us  p99=  1212.0us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        462400 msgs/s ( 1806.3 MiB/s)  batch p50= 2129.5us  p99=  2372.2us
  nats Core PUB+SUB   (non-persistent, pipelined)                 733220 msgs/s ( 2864.1 MiB/s)  batch p50= 1204.7us  p99=  1723.3us
  nats JS Memory pub  (bounded stream, pipelined)                 229470 msgs/s (  896.4 MiB/s)  batch p50= 4587.4us  p99=  5333.3us
  rvisor Ring append  (WAL buffered, durable=true)                122087 msgs/s (  476.9 MiB/s)  batch p50= 8417.9us  p99=  8467.6us
  nats JS File pub    (default sync=2m, buffered)                 176933 msgs/s (  691.1 MiB/s)  batch p50= 5442.7us  p99=  6461.9us
  rvisor Ring append  (WAL fdatasync, durable=true)                37458 msgs/s (  146.3 MiB/s)  batch p50=25850.4us  p99= 36901.1us
  nats JS File pub    (sync_interval=always fsync)                   724 msgs/s (    2.8 MiB/s)  batch p50=1414913.3us  p99=1414913.3us
  rvisor Ring fetch   (mem, durable=false)                        575101 msgs/s ( 2246.5 MiB/s)  batch p50= 1078.9us  p99=  2084.8us
  nats JS Memory pull (ack_policy=none)                           354035 msgs/s ( 1382.9 MiB/s)  batch p50= 2985.2us  p99=  3457.1us
  rvisor Ring fetch   (WAL buffered)                              445640 msgs/s ( 1740.8 MiB/s)  batch p50= 1126.4us  p99=  4629.7us
  nats JS File pull   (default sync=2m)                           329592 msgs/s ( 1287.5 MiB/s)  batch p50= 2617.9us  p99=  4234.7us
  rvisor Ring fetch   (WAL fdatasync)                             801077 msgs/s ( 3129.2 MiB/s)  batch p50= 1134.4us  p99=  2878.2us
  nats JS File pull   (sync_interval=always)                      143152 msgs/s (  559.2 MiB/s)  batch p50= 7152.9us  p99=  7152.9us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                20828406 msgs/s ( 1271.3 MiB/s)  wave p50=  337.5us  p99=   967.2us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2856495 msgs/s ( 2789.5 MiB/s)  wave p50=  525.2us  p99=  1507.0us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   344132 msgs/s | put=   742473 (p50=  80.3us) | consume=   641432 (p50=  81.7us, p99=  140.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   238728 msgs/s | put=   728599 (p50=  82.7us) | consume=   355067 (p50= 166.6us, p99=  241.7us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   174251 msgs/s | put=   342751 (p50= 182.0us) | consume=   354451 (p50= 178.7us, p99=  252.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   107159 msgs/s | put=   317668 (p50= 185.1us) | consume=   161709 (p50= 373.2us, p99=  904.6us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   441114 msgs/s | put=   783421 (p50=  77.7us) | consume=  1009559 (p50= 177.8us, p99= 3914.7us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   151488 msgs/s | put=   308308 (p50= 187.5us) | consume=   297825 (p50= 781.7us, p99= 1985.3us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   987288 msgs/s | put=  2750794 (p50=  86.2us) | consume=  1540014 (p50=  96.8us, p99=  183.0us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   722054 msgs/s | put=  2848122 (p50=  86.1us) | consume=   967277 (p50= 186.2us, p99=  339.8us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   329139 msgs/s | put=   578977 (p50= 349.3us) | consume=   762749 (p50= 312.6us, p99=  673.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   212614 msgs/s | put=   572923 (p50= 361.0us) | consume=   338074 (p50= 688.4us, p99= 1568.3us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1160926 msgs/s | put=  2979086 (p50=  81.3us) | consume=  1902198 (p50= 227.2us, p99= 4458.4us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   237221 msgs/s | put=   573061 (p50= 363.7us) | consume=   404781 (p50=2212.2us, p99= 4440.2us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   291311 msgs/s | put=   558353 (p50= 114.9us) | consume=   609095 (p50=  97.2us, p99=  154.0us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   208316 msgs/s | put=   678369 (p50=  91.0us) | consume=   300636 (p50= 184.9us, p99=  243.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   113799 msgs/s | put=   220607 (p50= 260.6us) | consume=   235046 (p50= 264.0us, p99=  558.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    88201 msgs/s | put=   236435 (p50= 240.0us) | consume=   140681 (p50= 423.8us, p99=  941.8us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   352961 msgs/s | put=   622318 (p50=  94.9us) | consume=   815476 (p50= 237.7us, p99= 1702.0us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   118754 msgs/s | put=   214291 (p50= 254.8us) | consume=   266366 (p50= 864.1us, p99= 2191.4us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   545253 msgs/s | put=  1776880 (p50= 132.3us) | consume=   786641 (p50= 148.2us, p99=  225.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   604813 msgs/s | put=  1972316 (p50= 120.7us) | consume=   872307 (p50= 256.2us, p99=  530.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   200098 msgs/s | put=   352391 (p50= 546.9us) | consume=   463005 (p50= 499.8us, p99=  749.3us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   145823 msgs/s | put=   308356 (p50= 691.3us) | consume=   276653 (p50= 832.4us, p99= 1279.9us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   582815 msgs/s | put=  1707765 (p50= 142.5us) | consume=   884761 (p50= 533.6us, p99= 5260.6us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   158920 msgs/s | put=   297735 (p50= 653.7us) | consume=   340857 (p50=2926.9us, p99= 4036.0us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 52.60s
```

### Run 2

```text
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/4986c3256271d585/out/comparator_bench-4986c3256271d585)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              12760 ops/s     op p50=   73.8us  p99=   132.6us
  valkey SET      (64B, 1c, P=1, mem)                              11952 ops/s     op p50=   80.0us  p99=   137.2us
  rvisor DictGet  (64B, 1c, P=1, mem)                              13123 ops/s     op p50=   73.0us  p99=   121.4us
  valkey GET      (64B, 1c, P=1, mem)                              12009 ops/s     op p50=   79.8us  p99=   132.9us
  rvisor DictPut  (64B, 1c, P=64, mem)                            685249 ops/s     wave p50=   88.8us  p99=   168.5us
  valkey SET      (64B, 1c, P=64, mem)                            613695 ops/s     wave p50=   99.7us  p99=   165.1us
  rvisor DictGet  (64B, 1c, P=64, mem)                            713579 ops/s     wave p50=   85.6us  p99=   150.1us
  valkey GET      (64B, 1c, P=64, mem)                            617075 ops/s     wave p50=   97.8us  p99=   196.1us
  rvisor DictPut  (64B, 16c, P=1, mem)                            142902 ops/s     op p50=  109.7us  p99=   172.5us
  valkey SET      (64B, 16c, P=1, mem)                             33783 ops/s     op p50=  458.8us  p99=   576.9us
  rvisor DictGet  (64B, 16c, P=1, mem)                            149344 ops/s     op p50=  106.3us  p99=   158.2us
  valkey GET      (64B, 16c, P=1, mem)                             32528 ops/s     op p50=  493.8us  p99=   562.5us
  rvisor DictPut  (64B, 16c, P=16, mem)                           999902 ops/s     wave p50=  237.8us  p99=   522.0us
  valkey SET      (64B, 16c, P=16, mem)                           438442 ops/s     wave p50=  579.1us  p99=   726.3us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2104294 ops/s     wave p50=  116.3us  p99=   177.0us
  valkey GET      (64B, 16c, P=16, mem)                           444800 ops/s     wave p50=  570.0us  p99=   687.3us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12388 ops/s     op p50=   77.2us  p99=   128.0us
  valkey SET      (1024B, 1c, P=1, mem)                            12018 ops/s     op p50=   79.8us  p99=   133.2us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            13264 ops/s     op p50=   72.1us  p99=   119.5us
  valkey GET      (1024B, 1c, P=1, mem)                            11824 ops/s     op p50=   80.9us  p99=   142.4us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          570720 ops/s     wave p50=  109.2us  p99=   168.7us
  valkey SET      (1024B, 1c, P=64, mem)                          304074 ops/s     wave p50=  209.3us  p99=   262.5us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          627125 ops/s     wave p50=   95.7us  p99=   190.0us
  valkey GET      (1024B, 1c, P=64, mem)                          576979 ops/s     wave p50=  106.4us  p99=   181.8us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          144738 ops/s     op p50=  108.4us  p99=   161.7us
  valkey SET      (1024B, 16c, P=1, mem)                           34951 ops/s     op p50=  453.4us  p99=   516.8us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          145085 ops/s     op p50=  108.3us  p99=   157.6us
  valkey GET      (1024B, 16c, P=1, mem)                           34431 ops/s     op p50=  459.2us  p99=   561.9us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         875701 ops/s     wave p50=  271.9us  p99=   593.9us
  valkey SET      (1024B, 16c, P=16, mem)                         409539 ops/s     wave p50=  606.5us  p99=   805.9us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        2017880 ops/s     wave p50=  120.8us  p99=   174.3us
  valkey GET      (1024B, 16c, P=16, mem)                         450015 ops/s     wave p50=  557.3us  p99=   689.4us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                            716501 keys/s    batch p50=   84.8us  p99=   132.1us
  valkey MSET     (64B, 1c, B=64, mem)                            673439 keys/s    batch p50=   90.5us  p99=   145.4us
  rvisor DictGet  (64B, 1c, B=64, mem)                            756383 keys/s    batch p50=   81.0us  p99=   124.1us
  valkey MGET     (64B, 1c, B=64, mem)                            675955 keys/s    batch p50=   89.0us  p99=   162.8us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2500252 keys/s    batch p50=  151.0us  p99=  1846.9us
  valkey MSET     (64B, 16c, B=64, mem)                          1818361 keys/s    batch p50=  547.1us  p99=   722.0us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8374838 keys/s    batch p50=  117.6us  p99=   167.1us
  valkey MGET     (64B, 16c, B=64, mem)                          1876822 keys/s    batch p50=  524.4us  p99=   794.2us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          568997 keys/s    batch p50=  104.9us  p99=   203.0us
  valkey MSET     (1024B, 1c, B=64, mem)                          551821 keys/s    batch p50=  110.4us  p99=   179.3us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          611167 keys/s    batch p50=  100.7us  p99=   165.1us
  valkey MGET     (1024B, 1c, B=64, mem)                          572205 keys/s    batch p50=  105.6us  p99=   217.6us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2082316 keys/s    batch p50=  232.9us  p99=  1960.5us
  valkey MSET     (1024B, 16c, B=64, mem)                        1249222 keys/s    batch p50=  800.9us  p99=  1050.5us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        5273347 keys/s    batch p50=  183.3us  p99=   310.3us
  valkey MGET     (1024B, 16c, B=64, mem)                        1382845 keys/s    batch p50=  702.7us  p99=  1268.8us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    13061 ops/s     op p50=   72.8us  p99=   127.3us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     11916 ops/s     op p50=   80.5us  p99=   137.5us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      837 ops/s     op p50= 1176.5us  p99=  1415.2us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    11861 ops/s     op p50=   80.3us  p99=   142.3us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 857 ops/s     op p50= 1163.0us  p99=  1417.2us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  142171 ops/s     op p50=  108.9us  p99=   170.6us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    84843 ops/s     op p50=  137.7us  p99=   591.4us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    5659 ops/s     op p50= 2768.6us  p99=  5013.5us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   34501 ops/s     op p50=  463.3us  p99=   532.0us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               8389 ops/s     op p50= 1712.6us  p99=  3320.6us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 330021 keys/s    batch p50= 3005.9us  p99=  4794.1us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            406795 keys/s    batch p50= 2265.7us  p99=  6160.8us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 12450 ops/s     op p50=   77.0us  p99=   133.9us
  valkey INCRBY     (1c, P=1, mem)                                 11685 ops/s     op p50=   82.9us  p99=   152.3us
  rvisor CounterAdd (1c, P=64, mem)                               739948 ops/s     wave p50=   83.5us  p99=   135.0us
  valkey INCRBY     (1c, P=64, mem)                               619656 ops/s     wave p50=   99.2us  p99=   173.7us
  rvisor CounterAdd (16c, P=1, mem)                               176584 ops/s     op p50=  102.8us  p99=   171.9us
  valkey INCRBY     (16c, P=1, mem)                                29041 ops/s     op p50=  526.2us  p99=  1078.9us
  rvisor CounterAdd (16c, P=16, mem)                             2949455 ops/s     wave p50=   61.1us  p99=   236.7us
  valkey INCRBY     (16c, P=16, mem)                              429930 ops/s     wave p50=  578.4us  p99=   812.4us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         715 ops/s     op p50= 1262.0us  p99=  5210.4us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    853 ops/s     op p50= 1152.0us  p99=  1435.2us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                       4880 ops/s     op p50= 2896.9us  p99=  7600.4us
  valkey INCRBY     (16c, P=1, appendfsync=always)                  9357 ops/s     op p50= 1541.0us  p99=  3071.0us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                      5169 ops/s     wave p50=47994.6us  p99= 55745.0us
  valkey INCRBY     (16c, P=16, appendfsync=always)               116662 ops/s     wave p50= 1817.1us  p99=  3216.3us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             12865 ops/s     op p50=   74.6us  p99=   125.4us
  valkey Lua EVAL bound (1c, P=1, mem)                             10122 ops/s     op p50=   95.7us  p99=   159.9us
  rvisor BoundedCounter (16c, P=1, mem)                           145139 ops/s     op p50=  108.3us  p99=   173.4us
  valkey Lua EVAL bound (16c, P=1, mem)                            31088 ops/s     op p50=  502.5us  p99=   640.5us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4077 cycles/s  cycle p50=  238.6us  p99=   354.1us
  rvisor Lock (1c, WAL buffered)                                    4080 cycles/s  cycle p50=  240.1us  p99=   350.4us
  rvisor Lock (1c, WAL fdatasync)                                    424 cycles/s  cycle p50= 2340.6us  p99=  2594.2us
  valkey Lock (1c, appendonly=no)                                   3653 cycles/s  cycle p50=  267.0us  p99=   389.9us
  valkey Lock (1c, appendfsync=always)                               422 cycles/s  cycle p50= 2358.1us  p99=  2647.2us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  49958 cycles/s  cycle p50=  329.3us  p99=   545.1us
  rvisor Lock (16c, WAL buffered)                                  38559 cycles/s  cycle p50=  384.5us  p99=   716.9us
  rvisor Lock (16c, WAL fdatasync)                                  2857 cycles/s  cycle p50= 5550.5us  p99=  6757.6us
  valkey Lock (16c, appendonly=no)                                 10390 cycles/s  cycle p50= 1553.9us  p99=  2113.8us
  valkey Lock (16c, appendfsync=always)                             3400 cycles/s  cycle p50= 4482.9us  p99=  6102.8us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        697091 msgs/s (   42.5 MiB/s)  batch p50=   88.3us  p99=   144.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                 456658 msgs/s (   27.9 MiB/s)  batch p50=  135.4us  p99=   269.1us
  nats JS Memory pub  (bounded stream, pipelined)                 318135 msgs/s (   19.4 MiB/s)  batch p50=  180.7us  p99=   563.4us
  rvisor Ring append  (WAL buffered, durable=true)                607327 msgs/s (   37.1 MiB/s)  batch p50=  100.5us  p99=   177.4us
  nats JS File pub    (default sync=2m, buffered)                 219971 msgs/s (   13.4 MiB/s)  batch p50=  276.9us  p99=   559.4us
  rvisor Ring append  (WAL fdatasync, durable=true)                43104 msgs/s (    2.6 MiB/s)  batch p50= 1315.3us  p99=  1940.6us
  nats JS File pub    (sync_interval=always fsync)                   954 msgs/s (    0.1 MiB/s)  batch p50=65087.0us  p99= 69740.2us
  rvisor Ring fetch   (mem, durable=false)                        718637 msgs/s (   43.9 MiB/s)  batch p50=   81.5us  p99=   167.9us
  nats JS Memory pull (ack_policy=none)                           343596 msgs/s (   21.0 MiB/s)  batch p50=  183.6us  p99=   243.5us
  rvisor Ring fetch   (WAL buffered)                              790918 msgs/s (   48.3 MiB/s)  batch p50=   77.8us  p99=   119.3us
  nats JS File pull   (default sync=2m)                           295412 msgs/s (   18.0 MiB/s)  batch p50=  201.4us  p99=   460.9us
  rvisor Ring fetch   (WAL fdatasync)                             815998 msgs/s (   49.8 MiB/s)  batch p50=   76.1us  p99=    87.9us
  nats JS File pull   (sync_interval=always)                      255117 msgs/s (   15.6 MiB/s)  batch p50=  214.9us  p99=   234.9us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2588320 msgs/s (  158.0 MiB/s)  batch p50=   88.1us  p99=   200.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                1492786 msgs/s (   91.1 MiB/s)  batch p50=  164.8us  p99=   336.8us
  nats JS Memory pub  (bounded stream, pipelined)                 607822 msgs/s (   37.1 MiB/s)  batch p50=  377.3us  p99=  1036.9us
  rvisor Ring append  (WAL buffered, durable=true)               1752176 msgs/s (  106.9 MiB/s)  batch p50=  132.6us  p99=   307.7us
  nats JS File pub    (default sync=2m, buffered)                 365858 msgs/s (   22.3 MiB/s)  batch p50=  642.4us  p99=  1256.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               163132 msgs/s (   10.0 MiB/s)  batch p50= 1670.8us  p99=  1779.2us
  nats JS File pub    (sync_interval=always fsync)                   901 msgs/s (    0.1 MiB/s)  batch p50=282847.7us  p99=282847.7us
  rvisor Ring fetch   (mem, durable=false)                       2752038 msgs/s (  168.0 MiB/s)  batch p50=   86.8us  p99=   153.7us
  nats JS Memory pull (ack_policy=none)                           775623 msgs/s (   47.3 MiB/s)  batch p50=  315.6us  p99=   642.9us
  rvisor Ring fetch   (WAL buffered)                             2818755 msgs/s (  172.0 MiB/s)  batch p50=   85.2us  p99=   120.9us
  nats JS File pull   (default sync=2m)                           654268 msgs/s (   39.9 MiB/s)  batch p50=  352.7us  p99=   985.3us
  rvisor Ring fetch   (WAL fdatasync)                            2800565 msgs/s (  170.9 MiB/s)  batch p50=   87.8us  p99=   107.6us
  nats JS File pull   (sync_interval=always)                      589414 msgs/s (   36.0 MiB/s)  batch p50=  383.8us  p99=   383.8us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5804556 msgs/s (  354.3 MiB/s)  batch p50=  138.1us  p99=   427.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                2913614 msgs/s (  177.8 MiB/s)  batch p50=  332.1us  p99=   413.8us
  nats JS Memory pub  (bounded stream, pipelined)                 947362 msgs/s (   57.8 MiB/s)  batch p50=  842.3us  p99=  1582.9us
  rvisor Ring append  (WAL buffered, durable=true)               3941992 msgs/s (  240.6 MiB/s)  batch p50=  229.3us  p99=   386.0us
  nats JS File pub    (default sync=2m, buffered)                 470755 msgs/s (   28.7 MiB/s)  batch p50= 2008.1us  p99=  2574.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               664277 msgs/s (   40.5 MiB/s)  batch p50= 1516.6us  p99=  1728.9us
  nats JS File pub    (sync_interval=always fsync)                   883 msgs/s (    0.1 MiB/s)  batch p50=1159976.1us  p99=1159976.1us
  rvisor Ring fetch   (mem, durable=false)                       7164540 msgs/s (  437.3 MiB/s)  batch p50=  124.8us  p99=   136.2us
  nats JS Memory pull (ack_policy=none)                          1415166 msgs/s (   86.4 MiB/s)  batch p50=  610.6us  p99=  1263.6us
  rvisor Ring fetch   (WAL buffered)                             7711333 msgs/s (  470.7 MiB/s)  batch p50=  120.0us  p99=   143.7us
  nats JS File pull   (default sync=2m)                          1177877 msgs/s (   71.9 MiB/s)  batch p50=  713.1us  p99=  1054.9us
  rvisor Ring fetch   (WAL fdatasync)                            7581779 msgs/s (  462.8 MiB/s)  batch p50=  119.8us  p99=   173.4us
  nats JS File pull   (sync_interval=always)                      740765 msgs/s (   45.2 MiB/s)  batch p50= 1382.1us  p99=  1382.1us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        655985 msgs/s (  160.2 MiB/s)  batch p50=   92.8us  p99=   184.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 493130 msgs/s (  120.4 MiB/s)  batch p50=  134.9us  p99=   201.3us
  nats JS Memory pub  (bounded stream, pipelined)                 315335 msgs/s (   77.0 MiB/s)  batch p50=  183.0us  p99=   543.5us
  rvisor Ring append  (WAL buffered, durable=true)                492777 msgs/s (  120.3 MiB/s)  batch p50=  120.8us  p99=   262.8us
  nats JS File pub    (default sync=2m, buffered)                 212277 msgs/s (   51.8 MiB/s)  batch p50=  284.1us  p99=   580.7us
  rvisor Ring append  (WAL fdatasync, durable=true)                49578 msgs/s (   12.1 MiB/s)  batch p50= 1284.6us  p99=  1414.5us
  nats JS File pub    (sync_interval=always fsync)                   594 msgs/s (    0.1 MiB/s)  batch p50=69351.0us  p99= 72978.6us
  rvisor Ring fetch   (mem, durable=false)                        714610 msgs/s (  174.5 MiB/s)  batch p50=   85.7us  p99=   138.0us
  nats JS Memory pull (ack_policy=none)                           296424 msgs/s (   72.4 MiB/s)  batch p50=  205.4us  p99=   405.4us
  rvisor Ring fetch   (WAL buffered)                              755044 msgs/s (  184.3 MiB/s)  batch p50=   80.1us  p99=   124.1us
  nats JS File pull   (default sync=2m)                           254965 msgs/s (   62.2 MiB/s)  batch p50=  224.1us  p99=   454.8us
  rvisor Ring fetch   (WAL fdatasync)                             674272 msgs/s (  164.6 MiB/s)  batch p50=   79.2us  p99=   274.7us
  nats JS File pull   (sync_interval=always)                      146975 msgs/s (   35.9 MiB/s)  batch p50=  330.1us  p99=   478.5us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1838121 msgs/s (  448.8 MiB/s)  batch p50=  121.9us  p99=   321.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1347089 msgs/s (  328.9 MiB/s)  batch p50=  180.4us  p99=   291.5us
  nats JS Memory pub  (bounded stream, pipelined)                 594331 msgs/s (  145.1 MiB/s)  batch p50=  349.9us  p99=  1316.8us
  rvisor Ring append  (WAL buffered, durable=true)               1075385 msgs/s (  262.5 MiB/s)  batch p50=  222.6us  p99=   509.7us
  nats JS File pub    (default sync=2m, buffered)                 340950 msgs/s (   83.2 MiB/s)  batch p50=  675.0us  p99=  1236.9us
  rvisor Ring append  (WAL fdatasync, durable=true)               172333 msgs/s (   42.1 MiB/s)  batch p50= 1478.6us  p99=  1630.7us
  nats JS File pub    (sync_interval=always fsync)                   990 msgs/s (    0.2 MiB/s)  batch p50=255192.7us  p99=255192.7us
  rvisor Ring fetch   (mem, durable=false)                       2489934 msgs/s (  607.9 MiB/s)  batch p50=   95.9us  p99=   131.3us
  nats JS Memory pull (ack_policy=none)                           728145 msgs/s (  177.8 MiB/s)  batch p50=  333.0us  p99=   447.8us
  rvisor Ring fetch   (WAL buffered)                             2407800 msgs/s (  587.8 MiB/s)  batch p50=   97.4us  p99=   160.3us
  nats JS File pull   (default sync=2m)                           540568 msgs/s (  132.0 MiB/s)  batch p50=  388.5us  p99=  1077.2us
  rvisor Ring fetch   (WAL fdatasync)                            2389363 msgs/s (  583.3 MiB/s)  batch p50=  100.2us  p99=   135.3us
  nats JS File pull   (sync_interval=always)                      486877 msgs/s (  118.9 MiB/s)  batch p50=  461.8us  p99=   461.8us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       4036401 msgs/s (  985.4 MiB/s)  batch p50=  209.7us  p99=   627.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                2480860 msgs/s (  605.7 MiB/s)  batch p50=  361.7us  p99=   720.7us
  nats JS Memory pub  (bounded stream, pipelined)                 963299 msgs/s (  235.2 MiB/s)  batch p50=  864.8us  p99=  1921.6us
  rvisor Ring append  (WAL buffered, durable=true)               1541816 msgs/s (  376.4 MiB/s)  batch p50=  627.1us  p99=   870.2us
  nats JS File pub    (default sync=2m, buffered)                 436887 msgs/s (  106.7 MiB/s)  batch p50= 2259.4us  p99=  2897.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               544388 msgs/s (  132.9 MiB/s)  batch p50= 1845.2us  p99=  2253.7us
  nats JS File pub    (sync_interval=always fsync)                   886 msgs/s (    0.2 MiB/s)  batch p50=1155969.9us  p99=1155969.9us
  rvisor Ring fetch   (mem, durable=false)                       5569451 msgs/s ( 1359.7 MiB/s)  batch p50=  143.9us  p99=   217.7us
  nats JS Memory pull (ack_policy=none)                           979793 msgs/s (  239.2 MiB/s)  batch p50=  878.8us  p99=  1841.4us
  rvisor Ring fetch   (WAL buffered)                             5564013 msgs/s ( 1358.4 MiB/s)  batch p50=  144.5us  p99=   196.6us
  nats JS File pull   (default sync=2m)                           937144 msgs/s (  228.8 MiB/s)  batch p50=  778.4us  p99=  1549.7us
  rvisor Ring fetch   (WAL fdatasync)                            6073333 msgs/s ( 1482.7 MiB/s)  batch p50=  139.2us  p99=   255.9us
  nats JS File pull   (sync_interval=always)                      843686 msgs/s (  206.0 MiB/s)  batch p50= 1213.5us  p99=  1213.5us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        511849 msgs/s (  499.9 MiB/s)  batch p50=  115.7us  p99=   292.7us
  nats Core PUB+SUB   (non-persistent, pipelined)                 428814 msgs/s (  418.8 MiB/s)  batch p50=  148.2us  p99=   249.9us
  nats JS Memory pub  (bounded stream, pipelined)                 237460 msgs/s (  231.9 MiB/s)  batch p50=  229.2us  p99=   736.6us
  rvisor Ring append  (WAL buffered, durable=true)                298875 msgs/s (  291.9 MiB/s)  batch p50=  207.2us  p99=   468.1us
  nats JS File pub    (default sync=2m, buffered)                 167245 msgs/s (  163.3 MiB/s)  batch p50=  350.6us  p99=   881.5us
  rvisor Ring append  (WAL fdatasync, durable=true)                43622 msgs/s (   42.6 MiB/s)  batch p50= 1452.7us  p99=  1629.8us
  nats JS File pub    (sync_interval=always fsync)                   821 msgs/s (    0.8 MiB/s)  batch p50=78480.2us  p99= 78769.2us
  rvisor Ring fetch   (mem, durable=false)                        628033 msgs/s (  613.3 MiB/s)  batch p50=   94.4us  p99=   170.4us
  nats JS Memory pull (ack_policy=none)                           252683 msgs/s (  246.8 MiB/s)  batch p50=  247.2us  p99=   349.2us
  rvisor Ring fetch   (WAL buffered)                              617754 msgs/s (  603.3 MiB/s)  batch p50=   97.9us  p99=   174.5us
  nats JS File pull   (default sync=2m)                           219143 msgs/s (  214.0 MiB/s)  batch p50=  242.8us  p99=   764.1us
  rvisor Ring fetch   (WAL fdatasync)                             626049 msgs/s (  611.4 MiB/s)  batch p50=   91.7us  p99=   142.5us
  nats JS File pull   (sync_interval=always)                      134327 msgs/s (  131.2 MiB/s)  batch p50=  245.7us  p99=   329.0us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1145666 msgs/s ( 1118.8 MiB/s)  batch p50=  193.6us  p99=   603.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                1083996 msgs/s ( 1058.6 MiB/s)  batch p50=  214.5us  p99=   521.7us
  nats JS Memory pub  (bounded stream, pipelined)                 402455 msgs/s (  393.0 MiB/s)  batch p50=  528.8us  p99=  1524.3us
  rvisor Ring append  (WAL buffered, durable=true)                402889 msgs/s (  393.4 MiB/s)  batch p50=  599.2us  p99=   978.1us
  nats JS File pub    (default sync=2m, buffered)                 268569 msgs/s (  262.3 MiB/s)  batch p50=  856.5us  p99=  1566.1us
  rvisor Ring append  (WAL fdatasync, durable=true)               139017 msgs/s (  135.8 MiB/s)  batch p50= 1879.7us  p99=  2108.7us
  nats JS File pub    (sync_interval=always fsync)                   954 msgs/s (    0.9 MiB/s)  batch p50=253384.2us  p99=253384.2us
  rvisor Ring fetch   (mem, durable=false)                       1859748 msgs/s ( 1816.2 MiB/s)  batch p50=  120.7us  p99=   347.9us
  nats JS Memory pull (ack_policy=none)                           522079 msgs/s (  509.8 MiB/s)  batch p50=  440.5us  p99=   783.5us
  rvisor Ring fetch   (WAL buffered)                             1812698 msgs/s ( 1770.2 MiB/s)  batch p50=  123.5us  p99=   336.4us
  nats JS File pull   (default sync=2m)                           427432 msgs/s (  417.4 MiB/s)  batch p50=  421.5us  p99=  2128.4us
  rvisor Ring fetch   (WAL fdatasync)                            1885898 msgs/s ( 1841.7 MiB/s)  batch p50=  113.8us  p99=   191.9us
  nats JS File pull   (sync_interval=always)                      265331 msgs/s (  259.1 MiB/s)  batch p50=  429.4us  p99=   429.4us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1658582 msgs/s ( 1619.7 MiB/s)  batch p50=  540.5us  p99=   924.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                1749163 msgs/s ( 1708.2 MiB/s)  batch p50=  504.4us  p99=  1015.7us
  nats JS Memory pub  (bounded stream, pipelined)                 635054 msgs/s (  620.2 MiB/s)  batch p50= 1310.2us  p99=  2645.3us
  rvisor Ring append  (WAL buffered, durable=true)                465359 msgs/s (  454.5 MiB/s)  batch p50= 2139.6us  p99=  2523.0us
  nats JS File pub    (default sync=2m, buffered)                 363201 msgs/s (  354.7 MiB/s)  batch p50= 2670.6us  p99=  3444.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               157922 msgs/s (  154.2 MiB/s)  batch p50= 5108.1us  p99=  9941.8us
  nats JS File pub    (sync_interval=always fsync)                   952 msgs/s (    0.9 MiB/s)  batch p50=1075672.9us  p99=1075672.9us
  rvisor Ring fetch   (mem, durable=false)                       2619454 msgs/s ( 2558.1 MiB/s)  batch p50=  302.9us  p99=   436.0us
  nats JS Memory pull (ack_policy=none)                           836390 msgs/s (  816.8 MiB/s)  batch p50= 1157.1us  p99=  2066.3us
  rvisor Ring fetch   (WAL buffered)                             2600512 msgs/s ( 2539.6 MiB/s)  batch p50=  312.8us  p99=   355.0us
  nats JS File pull   (default sync=2m)                           634144 msgs/s (  619.3 MiB/s)  batch p50=  892.7us  p99=  3257.7us
  rvisor Ring fetch   (WAL fdatasync)                            2748265 msgs/s ( 2683.9 MiB/s)  batch p50=  305.1us  p99=   968.5us
  nats JS File pull   (sync_interval=always)                      429506 msgs/s (  419.4 MiB/s)  batch p50= 2383.9us  p99=  2383.9us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        308650 msgs/s ( 1205.7 MiB/s)  batch p50=  188.8us  p99=   383.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 330532 msgs/s ( 1291.1 MiB/s)  batch p50=  190.8us  p99=   282.8us
  nats JS Memory pub  (bounded stream, pipelined)                 149045 msgs/s (  582.2 MiB/s)  batch p50=  335.0us  p99=   910.5us
  rvisor Ring append  (WAL buffered, durable=true)                128082 msgs/s (  500.3 MiB/s)  batch p50=  461.5us  p99=   790.3us
  nats JS File pub    (default sync=2m, buffered)                 115277 msgs/s (  450.3 MiB/s)  batch p50=  516.9us  p99=  1180.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                33572 msgs/s (  131.1 MiB/s)  batch p50= 1657.7us  p99=  2691.6us
  nats JS File pub    (sync_interval=always fsync)                   722 msgs/s (    2.8 MiB/s)  batch p50=76520.0us  p99=100792.5us
  rvisor Ring fetch   (mem, durable=false)                        492562 msgs/s ( 1924.1 MiB/s)  batch p50=  115.8us  p99=   342.8us
  nats JS Memory pull (ack_policy=none)                           166738 msgs/s (  651.3 MiB/s)  batch p50=  373.2us  p99=   811.9us
  rvisor Ring fetch   (WAL buffered)                              514626 msgs/s ( 2010.3 MiB/s)  batch p50=  115.7us  p99=   192.7us
  nats JS File pull   (default sync=2m)                           159463 msgs/s (  622.9 MiB/s)  batch p50=  291.9us  p99=  1661.0us
  rvisor Ring fetch   (WAL fdatasync)                             492769 msgs/s ( 1924.9 MiB/s)  batch p50=  118.3us  p99=   177.6us
  nats JS File pull   (sync_interval=always)                      111630 msgs/s (  436.1 MiB/s)  batch p50=  355.0us  p99=   357.5us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        452912 msgs/s ( 1769.2 MiB/s)  batch p50=  508.4us  p99=   903.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 583540 msgs/s ( 2279.5 MiB/s)  batch p50=  442.0us  p99=   517.0us
  nats JS Memory pub  (bounded stream, pipelined)                 218151 msgs/s (  852.2 MiB/s)  batch p50= 1194.2us  p99=  1988.8us
  rvisor Ring append  (WAL buffered, durable=true)                119475 msgs/s (  466.7 MiB/s)  batch p50= 2071.4us  p99=  2546.2us
  nats JS File pub    (default sync=2m, buffered)                 165967 msgs/s (  648.3 MiB/s)  batch p50= 1430.4us  p99=  2109.4us
  rvisor Ring append  (WAL fdatasync, durable=true)                40515 msgs/s (  158.3 MiB/s)  batch p50= 7185.4us  p99=  8139.4us
  nats JS File pub    (sync_interval=always fsync)                   843 msgs/s (    3.3 MiB/s)  batch p50=298809.5us  p99=298809.5us
  rvisor Ring fetch   (mem, durable=false)                        693233 msgs/s ( 2707.9 MiB/s)  batch p50=  292.1us  p99=  1097.6us
  nats JS Memory pull (ack_policy=none)                           260537 msgs/s ( 1017.7 MiB/s)  batch p50=  999.9us  p99=  1372.1us
  rvisor Ring fetch   (WAL buffered)                              777701 msgs/s ( 3037.9 MiB/s)  batch p50=  285.6us  p99=   746.4us
  nats JS File pull   (default sync=2m)                           256548 msgs/s ( 1002.1 MiB/s)  batch p50=  604.1us  p99=  1924.5us
  rvisor Ring fetch   (WAL fdatasync)                             758046 msgs/s ( 2961.1 MiB/s)  batch p50=  304.1us  p99=   382.7us
  nats JS File pull   (sync_interval=always)                      151726 msgs/s (  592.7 MiB/s)  batch p50=  688.9us  p99=   688.9us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        463791 msgs/s ( 1811.7 MiB/s)  batch p50= 2151.1us  p99=  2359.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                 997202 msgs/s ( 3895.3 MiB/s)  batch p50=  998.3us  p99=  1205.9us
  nats JS Memory pub  (bounded stream, pipelined)                 189302 msgs/s (  739.5 MiB/s)  batch p50= 4809.2us  p99=  5965.2us
  rvisor Ring append  (WAL buffered, durable=true)                113715 msgs/s (  444.2 MiB/s)  batch p50= 9032.6us  p99=  9233.1us
  nats JS File pub    (default sync=2m, buffered)                 201730 msgs/s (  788.0 MiB/s)  batch p50= 4966.3us  p99=  5311.8us
  rvisor Ring append  (WAL fdatasync, durable=true)                65072 msgs/s (  254.2 MiB/s)  batch p50=13226.7us  p99= 25275.3us
  nats JS File pub    (sync_interval=always fsync)                   933 msgs/s (    3.6 MiB/s)  batch p50=1097828.1us  p99=1097828.1us
  rvisor Ring fetch   (mem, durable=false)                        652680 msgs/s ( 2549.5 MiB/s)  batch p50= 1009.3us  p99=  1303.8us
  nats JS Memory pull (ack_policy=none)                           346365 msgs/s ( 1353.0 MiB/s)  batch p50= 3156.6us  p99=  3596.1us
  rvisor Ring fetch   (WAL buffered)                              550132 msgs/s ( 2149.0 MiB/s)  batch p50= 1104.1us  p99=  1916.5us
  nats JS File pull   (default sync=2m)                           245604 msgs/s (  959.4 MiB/s)  batch p50= 3399.6us  p99=  6996.9us
  rvisor Ring fetch   (WAL fdatasync)                             928491 msgs/s ( 3626.9 MiB/s)  batch p50=  939.4us  p99=  1676.5us
  nats JS File pull   (sync_interval=always)                      176766 msgs/s (  690.5 MiB/s)  batch p50= 5792.7us  p99=  5792.7us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                20779511 msgs/s ( 1268.3 MiB/s)  wave p50=  337.9us  p99=   869.9us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2806817 msgs/s ( 2741.0 MiB/s)  wave p50=  435.7us  p99=  1524.6us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   350127 msgs/s | put=   761651 (p50=  79.4us) | consume=   648017 (p50=  79.6us, p99=  131.3us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   247414 msgs/s | put=   793454 (p50=  76.5us) | consume=   359519 (p50= 158.1us, p99=  250.0us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   169397 msgs/s | put=   342614 (p50= 180.2us) | consume=   335059 (p50= 185.5us, p99=  367.3us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   101014 msgs/s | put=   297627 (p50= 191.7us) | consume=   152912 (p50= 385.6us, p99= 1009.0us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   432254 msgs/s | put=   787314 (p50=  79.3us) | consume=   958484 (p50= 185.5us, p99= 4151.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   148235 msgs/s | put=   285522 (p50= 195.2us) | consume=   308289 (p50= 762.7us, p99= 1792.2us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=  1003036 msgs/s | put=  2957025 (p50=  83.8us) | consume=  1517922 (p50=  91.3us, p99=  190.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   733830 msgs/s | put=  2919500 (p50=  84.6us) | consume=   980211 (p50= 188.4us, p99=  317.2us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   334438 msgs/s | put=   586832 (p50= 358.8us) | consume=   777588 (p50= 304.9us, p99=  439.5us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   210160 msgs/s | put=   574226 (p50= 357.6us) | consume=   331476 (p50= 706.1us, p99= 1294.1us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1138915 msgs/s | put=  2758812 (p50=  89.8us) | consume=  1939662 (p50= 271.5us, p99= 4010.4us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   212795 msgs/s | put=   564270 (p50= 376.4us) | consume=   341629 (p50=2832.9us, p99= 4924.3us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   246138 msgs/s | put=   512062 (p50= 116.1us) | consume=   473961 (p50=  98.9us, p99=  145.6us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   212197 msgs/s | put=   657019 (p50=  93.0us) | consume=   313423 (p50= 178.9us, p99=  240.5us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   115127 msgs/s | put=   214898 (p50= 260.7us) | consume=   247973 (p50= 244.9us, p99=  408.1us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    86880 msgs/s | put=   220819 (p50= 258.7us) | consume=   143235 (p50= 424.8us, p99=  689.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   377332 msgs/s | put=   650544 (p50=  93.0us) | consume=   898463 (p50= 200.7us, p99= 2228.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   123638 msgs/s | put=   221800 (p50= 248.7us) | consume=   279361 (p50= 782.3us, p99= 2168.4us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   557867 msgs/s | put=  1909084 (p50= 124.4us) | consume=   788189 (p50= 139.9us, p99=  414.5us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   668845 msgs/s | put=  2146260 (p50= 112.2us) | consume=   971639 (p50= 222.4us, p99=  443.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   209137 msgs/s | put=   373998 (p50= 599.2us) | consume=   474443 (p50= 496.5us, p99= 1034.2us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   176281 msgs/s | put=   445654 (p50= 484.6us) | consume=   291640 (p50= 798.0us, p99= 1430.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   642472 msgs/s | put=  1705368 (p50= 112.1us) | consume=  1030816 (p50= 347.1us, p99= 5351.1us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   179107 msgs/s | put=   373720 (p50= 577.4us) | consume=   343945 (p50=2826.7us, p99= 4543.9us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 49.65s
```

### Run 3

```text
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/4986c3256271d585/out/comparator_bench-4986c3256271d585)

running 4 tests
test bench_1_dict_vs_valkey ... 
=== [1] Dict vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [1A] Single-key SET/GET (64B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (64B, 1c, P=1, mem)                              12945 ops/s     op p50=   74.1us  p99=   129.8us
  valkey SET      (64B, 1c, P=1, mem)                              12044 ops/s     op p50=   79.3us  p99=   138.3us
  rvisor DictGet  (64B, 1c, P=1, mem)                              12702 ops/s     op p50=   76.0us  p99=   124.2us
  valkey GET      (64B, 1c, P=1, mem)                              11736 ops/s     op p50=   81.2us  p99=   142.8us
  rvisor DictPut  (64B, 1c, P=64, mem)                            683452 ops/s     wave p50=   90.0us  p99=   142.2us
  valkey SET      (64B, 1c, P=64, mem)                            621658 ops/s     wave p50=   97.8us  p99=   182.7us
  rvisor DictGet  (64B, 1c, P=64, mem)                            722443 ops/s     wave p50=   85.3us  p99=   141.3us
  valkey GET      (64B, 1c, P=64, mem)                            635359 ops/s     wave p50=   96.9us  p99=   143.7us
  rvisor DictPut  (64B, 16c, P=1, mem)                            148350 ops/s     op p50=  107.7us  p99=   180.5us
  valkey SET      (64B, 16c, P=1, mem)                             34299 ops/s     op p50=  461.7us  p99=   535.9us
  rvisor DictGet  (64B, 16c, P=1, mem)                            145150 ops/s     op p50=  108.2us  p99=   160.8us
  valkey GET      (64B, 16c, P=1, mem)                             34935 ops/s     op p50=  450.8us  p99=   548.7us
  rvisor DictPut  (64B, 16c, P=16, mem)                          1018757 ops/s     wave p50=  232.5us  p99=   528.7us
  valkey SET      (64B, 16c, P=16, mem)                           499108 ops/s     wave p50=  503.3us  p99=   612.0us
  rvisor DictGet  (64B, 16c, P=16, mem)                          2211498 ops/s     wave p50=  110.4us  p99=   161.5us
  valkey GET      (64B, 16c, P=16, mem)                           512950 ops/s     wave p50=  490.4us  p99=   588.3us

--- [1A] Single-key SET/GET (1024B, durable=false vs Valkey appendonly=no) ---
  rvisor DictPut  (1024B, 1c, P=1, mem)                            12667 ops/s     op p50=   75.0us  p99=   134.9us
  valkey SET      (1024B, 1c, P=1, mem)                            11653 ops/s     op p50=   81.7us  p99=   144.9us
  rvisor DictGet  (1024B, 1c, P=1, mem)                            13160 ops/s     op p50=   72.2us  p99=   125.0us
  valkey GET      (1024B, 1c, P=1, mem)                            11647 ops/s     op p50=   81.4us  p99=   141.6us
  rvisor DictPut  (1024B, 1c, P=64, mem)                          581661 ops/s     wave p50=  106.5us  p99=   163.3us
  valkey SET      (1024B, 1c, P=64, mem)                          298480 ops/s     wave p50=  211.2us  p99=   367.8us
  rvisor DictGet  (1024B, 1c, P=64, mem)                          618299 ops/s     wave p50=   97.5us  p99=   186.3us
  valkey GET      (1024B, 1c, P=64, mem)                          565834 ops/s     wave p50=  108.2us  p99=   163.2us
  rvisor DictPut  (1024B, 16c, P=1, mem)                          143137 ops/s     op p50=  109.0us  p99=   166.8us
  valkey SET      (1024B, 16c, P=1, mem)                           33609 ops/s     op p50=  471.7us  p99=   556.6us
  rvisor DictGet  (1024B, 16c, P=1, mem)                          143422 ops/s     op p50=  109.5us  p99=   165.9us
  valkey GET      (1024B, 16c, P=1, mem)                           31172 ops/s     op p50=  507.8us  p99=   692.5us
  rvisor DictPut  (1024B, 16c, P=16, mem)                         686710 ops/s     wave p50=  342.5us  p99=   834.3us
  valkey SET      (1024B, 16c, P=16, mem)                         407858 ops/s     wave p50=  616.7us  p99=   802.0us
  rvisor DictGet  (1024B, 16c, P=16, mem)                        1857534 ops/s     wave p50=  126.1us  p99=   210.4us
  valkey GET      (1024B, 16c, P=16, mem)                         429912 ops/s     wave p50=  583.1us  p99=   713.7us

--- [1B] Batch DictPut/DictGet vs Valkey MSET/MGET (batch=64, durable=false vs appendonly=no) ---
  rvisor DictPut  (64B, 1c, B=64, mem)                            650312 keys/s    batch p50=   94.7us  p99=   151.8us
  valkey MSET     (64B, 1c, B=64, mem)                            630396 keys/s    batch p50=   96.8us  p99=   150.0us
  rvisor DictGet  (64B, 1c, B=64, mem)                            694101 keys/s    batch p50=   87.4us  p99=   158.9us
  valkey MGET     (64B, 1c, B=64, mem)                            647400 keys/s    batch p50=   93.5us  p99=   146.0us
  rvisor DictPut  (64B, 16c, B=64, mem)                          2420076 keys/s    batch p50=  145.6us  p99=  1857.6us
  valkey MSET     (64B, 16c, B=64, mem)                          1744990 keys/s    batch p50=  572.4us  p99=   723.8us
  rvisor DictGet  (64B, 16c, B=64, mem)                          8052474 keys/s    batch p50=  121.4us  p99=   180.3us
  valkey MGET     (64B, 16c, B=64, mem)                          1868879 keys/s    batch p50=  536.4us  p99=   645.5us
  rvisor DictPut  (1024B, 1c, B=64, mem)                          550509 keys/s    batch p50=  109.3us  p99=   216.3us
  valkey MSET     (1024B, 1c, B=64, mem)                          521323 keys/s    batch p50=  116.6us  p99=   182.3us
  rvisor DictGet  (1024B, 1c, B=64, mem)                          554027 keys/s    batch p50=  104.2us  p99=   250.2us
  valkey MGET     (1024B, 1c, B=64, mem)                          566139 keys/s    batch p50=  108.2us  p99=   206.7us
  rvisor DictPut  (1024B, 16c, B=64, mem)                        2032505 keys/s    batch p50=  214.0us  p99=  2086.4us
  valkey MSET     (1024B, 16c, B=64, mem)                        1257750 keys/s    batch p50=  794.1us  p99=  1011.0us
  rvisor DictGet  (1024B, 16c, B=64, mem)                        5299378 keys/s    batch p50=  184.2us  p99=   318.4us
  valkey MGET     (1024B, 16c, B=64, mem)                        1302585 keys/s    batch p50=  749.6us  p99=  1236.1us

--- [1C] Dict Durability Comparison (64B SET, P=1, 1c & 16c, plus B=64 16c) ---
  rvisor DictPut  (64B, 1c, P=1, durable=false)                    12004 ops/s     op p50=   81.0us  p99=   142.5us
  rvisor DictPut  (64B, 1c, P=1, WAL buffered)                     11261 ops/s     op p50=   85.3us  p99=   141.2us
  rvisor DictPut  (64B, 1c, P=1, WAL fdatasync)                      848 ops/s     op p50= 1154.4us  p99=  1561.6us
  valkey SET      (64B, 1c, P=1, appendonly=no)                    11018 ops/s     op p50=   86.5us  p99=   150.1us
  valkey SET      (64B, 1c, P=1, appendfsync=always)                 490 ops/s     op p50= 1443.8us  p99= 10443.3us
  rvisor DictPut  (64B, 16c, P=1, durable=false)                  153817 ops/s     op p50=  107.3us  p99=   174.9us
  rvisor DictPut  (64B, 16c, P=1, WAL buffered)                    83221 ops/s     op p50=  142.0us  p99=   597.8us
  rvisor DictPut  (64B, 16c, P=1, WAL fdatasync)                    6011 ops/s     op p50= 2668.5us  p99=  3469.6us
  valkey SET      (64B, 16c, P=1, appendonly=no)                   32848 ops/s     op p50=  468.5us  p99=   680.3us
  valkey SET      (64B, 16c, P=1, appendfsync=always)               8279 ops/s     op p50= 1706.9us  p99=  3783.7us
  rvisor DictPut  (64B, 16c, B=64, WAL fdatasync)                 337285 keys/s    batch p50= 3037.0us  p99=  3455.5us
  valkey MSET     (64B, 16c, B=64, appendfsync=always)            470372 keys/s    batch p50= 1956.3us  p99=  3652.4us
ok
test bench_2_counter_vs_valkey ... 
=== [2] Counter vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [2A] CounterAdd vs Valkey INCRBY (durable=false vs appendonly=no) ---
  rvisor CounterAdd (1c, P=1, mem)                                 12178 ops/s     op p50=   77.4us  p99=   138.3us
  valkey INCRBY     (1c, P=1, mem)                                 11500 ops/s     op p50=   83.9us  p99=   140.2us
  rvisor CounterAdd (1c, P=64, mem)                               758389 ops/s     wave p50=   81.2us  p99=   145.1us
  valkey INCRBY     (1c, P=64, mem)                               620901 ops/s     wave p50=   99.5us  p99=   153.5us
  rvisor CounterAdd (16c, P=1, mem)                               144346 ops/s     op p50=  108.4us  p99=   165.6us
  valkey INCRBY     (16c, P=1, mem)                                34691 ops/s     op p50=  457.0us  p99=   533.2us
  rvisor CounterAdd (16c, P=16, mem)                             2158119 ops/s     wave p50=  111.4us  p99=   180.4us
  valkey INCRBY     (16c, P=16, mem)                              499528 ops/s     wave p50=  502.7us  p99=   592.4us

--- [2B] CounterAdd vs Valkey INCRBY (WAL fdatasync vs appendfsync=always) ---
  rvisor CounterAdd (1c, P=1, WAL fdatasync)                         749 ops/s     op p50= 1271.2us  p99=  2623.9us
  valkey INCRBY     (1c, P=1, appendfsync=always)                    863 ops/s     op p50= 1146.1us  p99=  1348.8us
  rvisor CounterAdd (16c, P=1, WAL fdatasync)                       5627 ops/s     op p50= 2845.7us  p99=  3536.3us
  valkey INCRBY     (16c, P=1, appendfsync=always)                  8718 ops/s     op p50= 1654.8us  p99=  3322.4us
  rvisor CounterAdd (16c, P=16, WAL fdatasync)                      3286 ops/s     wave p50=41963.4us  p99=327046.3us
  valkey INCRBY     (16c, P=16, appendfsync=always)               129002 ops/s     wave p50= 1670.1us  p99=  2956.1us

--- [2C] Bounded Counter (min=0, max=1_000_000) vs Valkey Lua EVAL (mem, P=1) ---
  rvisor BoundedCounter (1c, P=1, mem)                             11591 ops/s     op p50=   80.6us  p99=   144.5us
  valkey Lua EVAL bound (1c, P=1, mem)                              8777 ops/s     op p50=  109.9us  p99=   182.9us
  rvisor BoundedCounter (16c, P=1, mem)                           372358 ops/s     op p50=   18.8us  p99=   106.8us
  valkey Lua EVAL bound (16c, P=1, mem)                            29019 ops/s     op p50=  516.6us  p99=   779.4us
ok
test bench_3_lock_vs_valkey ... 
=== [3] Lock (acquire + check + release) vs Valkey 7.2 (TCP loopback 127.0.0.1) ===

--- [3] Lock acquire+check+release (1c, disjoint keys) ---
  rvisor Lock (1c, InMemory log)                                    4126 cycles/s  cycle p50=  235.7us  p99=   335.9us
  rvisor Lock (1c, WAL buffered)                                    4015 cycles/s  cycle p50=  245.1us  p99=   384.1us
  rvisor Lock (1c, WAL fdatasync)                                    370 cycles/s  cycle p50= 2572.9us  p99=  3586.7us
  valkey Lock (1c, appendonly=no)                                   4024 cycles/s  cycle p50=  296.1us  p99=   534.3us
  valkey Lock (1c, appendfsync=always)                               227 cycles/s  cycle p50= 4055.4us  p99=  6976.7us

--- [3] Lock acquire+check+release (16c, disjoint keys) ---
  rvisor Lock (16c, InMemory log)                                  88709 cycles/s  cycle p50=  116.0us  p99=   490.8us
  rvisor Lock (16c, WAL buffered)                                  55913 cycles/s  cycle p50=  216.5us  p99=   970.9us
  rvisor Lock (16c, WAL fdatasync)                                  2164 cycles/s  cycle p50= 6970.0us  p99= 11330.9us
  valkey Lock (16c, appendonly=no)                                 10717 cycles/s  cycle p50= 1454.6us  p99=  2012.9us
  valkey Lock (16c, appendfsync=always)                             3173 cycles/s  cycle p50= 4733.7us  p99=  9172.5us
ok
test bench_4_ring_and_queue_vs_nats ... 
=== [4] Ring & Queue vs NATS 2.10 (Core & JetStream, TCP loopback 127.0.0.1) ===

--- [4A] Ring Append & Fetch (64B) ---
  [payload=64B, batch=64]
  rvisor Ring append  (mem, durable=false)                        715694 msgs/s (   43.7 MiB/s)  batch p50=   86.3us  p99=   142.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 467391 msgs/s (   28.5 MiB/s)  batch p50=  135.2us  p99=   194.3us
  nats JS Memory pub  (bounded stream, pipelined)                 323362 msgs/s (   19.7 MiB/s)  batch p50=  182.6us  p99=   616.2us
  rvisor Ring append  (WAL buffered, durable=true)                605593 msgs/s (   37.0 MiB/s)  batch p50=  101.3us  p99=   186.0us
  nats JS File pub    (default sync=2m, buffered)                 216158 msgs/s (   13.2 MiB/s)  batch p50=  279.3us  p99=   543.2us
  rvisor Ring append  (WAL fdatasync, durable=true)                45227 msgs/s (    2.8 MiB/s)  batch p50= 1352.9us  p99=  1743.8us
  nats JS File pub    (sync_interval=always fsync)                   994 msgs/s (    0.1 MiB/s)  batch p50=64504.1us  p99= 65148.7us
  rvisor Ring fetch   (mem, durable=false)                        788276 msgs/s (   48.1 MiB/s)  batch p50=   77.7us  p99=   124.8us
  nats JS Memory pull (ack_policy=none)                           332551 msgs/s (   20.3 MiB/s)  batch p50=  182.6us  p99=   372.6us
  rvisor Ring fetch   (WAL buffered)                              772054 msgs/s (   47.1 MiB/s)  batch p50=   78.1us  p99=   129.8us
  nats JS File pull   (default sync=2m)                           300286 msgs/s (   18.3 MiB/s)  batch p50=  202.5us  p99=   480.6us
  rvisor Ring fetch   (WAL fdatasync)                             785284 msgs/s (   47.9 MiB/s)  batch p50=   77.3us  p99=    93.5us
  nats JS File pull   (sync_interval=always)                      255034 msgs/s (   15.6 MiB/s)  batch p50=  203.6us  p99=   256.6us
  [payload=64B, batch=256]
  rvisor Ring append  (mem, durable=false)                       2596212 msgs/s (  158.5 MiB/s)  batch p50=   87.8us  p99=   265.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                1457348 msgs/s (   88.9 MiB/s)  batch p50=  165.6us  p99=   327.3us
  nats JS Memory pub  (bounded stream, pipelined)                 600230 msgs/s (   36.6 MiB/s)  batch p50=  348.5us  p99=  1139.9us
  rvisor Ring append  (WAL buffered, durable=true)               1869493 msgs/s (  114.1 MiB/s)  batch p50=  128.6us  p99=   289.0us
  nats JS File pub    (default sync=2m, buffered)                 385489 msgs/s (   23.5 MiB/s)  batch p50=  625.4us  p99=  1123.8us
  rvisor Ring append  (WAL fdatasync, durable=true)               205004 msgs/s (   12.5 MiB/s)  batch p50= 1221.0us  p99=  1363.8us
  nats JS File pub    (sync_interval=always fsync)                   868 msgs/s (    0.1 MiB/s)  batch p50=276530.7us  p99=276530.7us
  rvisor Ring fetch   (mem, durable=false)                       2862336 msgs/s (  174.7 MiB/s)  batch p50=   84.7us  p99=   119.2us
  nats JS Memory pull (ack_policy=none)                           767481 msgs/s (   46.8 MiB/s)  batch p50=  307.2us  p99=   457.9us
  rvisor Ring fetch   (WAL buffered)                             2886933 msgs/s (  176.2 MiB/s)  batch p50=   83.8us  p99=   109.4us
  nats JS File pull   (default sync=2m)                           649992 msgs/s (   39.7 MiB/s)  batch p50=  342.0us  p99=   672.9us
  rvisor Ring fetch   (WAL fdatasync)                            2818385 msgs/s (  172.0 MiB/s)  batch p50=   85.1us  p99=   111.1us
  nats JS File pull   (sync_interval=always)                      547035 msgs/s (   33.4 MiB/s)  batch p50=  420.1us  p99=   420.1us
  [payload=64B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       5740164 msgs/s (  350.4 MiB/s)  batch p50=  137.9us  p99=   417.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                3078846 msgs/s (  187.9 MiB/s)  batch p50=  315.4us  p99=   377.9us
  nats JS Memory pub  (bounded stream, pipelined)                 965181 msgs/s (   58.9 MiB/s)  batch p50=  841.9us  p99=  1606.3us
  rvisor Ring append  (WAL buffered, durable=true)               3890696 msgs/s (  237.5 MiB/s)  batch p50=  231.1us  p99=   489.2us
  nats JS File pub    (default sync=2m, buffered)                 459215 msgs/s (   28.0 MiB/s)  batch p50= 2190.3us  p99=  2588.4us
  rvisor Ring append  (WAL fdatasync, durable=true)               439491 msgs/s (   26.8 MiB/s)  batch p50= 1582.2us  p99=  8500.7us
  nats JS File pub    (sync_interval=always fsync)                   832 msgs/s (    0.1 MiB/s)  batch p50=1231044.5us  p99=1231044.5us
  rvisor Ring fetch   (mem, durable=false)                       7265619 msgs/s (  443.5 MiB/s)  batch p50=  119.7us  p99=   200.7us
  nats JS Memory pull (ack_policy=none)                          1477477 msgs/s (   90.2 MiB/s)  batch p50=  575.6us  p99=  1158.3us
  rvisor Ring fetch   (WAL buffered)                             7654015 msgs/s (  467.2 MiB/s)  batch p50=  120.1us  p99=   151.4us
  nats JS File pull   (default sync=2m)                          1187903 msgs/s (   72.5 MiB/s)  batch p50=  728.3us  p99=  1202.5us
  rvisor Ring fetch   (WAL fdatasync)                            7520096 msgs/s (  459.0 MiB/s)  batch p50=  121.4us  p99=   166.3us
  nats JS File pull   (sync_interval=always)                      655488 msgs/s (   40.0 MiB/s)  batch p50= 1561.9us  p99=  1561.9us

--- [4A] Ring Append & Fetch (256B) ---
  [payload=256B, batch=64]
  rvisor Ring append  (mem, durable=false)                        676803 msgs/s (  165.2 MiB/s)  batch p50=   90.1us  p99=   165.5us
  nats Core PUB+SUB   (non-persistent, pipelined)                 487300 msgs/s (  119.0 MiB/s)  batch p50=  133.3us  p99=   272.2us
  nats JS Memory pub  (bounded stream, pipelined)                 281701 msgs/s (   68.8 MiB/s)  batch p50=  200.7us  p99=   822.6us
  rvisor Ring append  (WAL buffered, durable=true)                500976 msgs/s (  122.3 MiB/s)  batch p50=  124.3us  p99=   218.9us
  nats JS File pub    (default sync=2m, buffered)                 202843 msgs/s (   49.5 MiB/s)  batch p50=  296.1us  p99=   721.0us
  rvisor Ring append  (WAL fdatasync, durable=true)                40471 msgs/s (    9.9 MiB/s)  batch p50= 1479.9us  p99=  2584.8us
  nats JS File pub    (sync_interval=always fsync)                   648 msgs/s (    0.2 MiB/s)  batch p50=98302.6us  p99= 98975.0us
  rvisor Ring fetch   (mem, durable=false)                        757338 msgs/s (  184.9 MiB/s)  batch p50=   81.4us  p99=   126.5us
  nats JS Memory pull (ack_policy=none)                           262124 msgs/s (   64.0 MiB/s)  batch p50=  230.2us  p99=   484.9us
  rvisor Ring fetch   (WAL buffered)                              734210 msgs/s (  179.3 MiB/s)  batch p50=   82.2us  p99=   130.4us
  nats JS File pull   (default sync=2m)                           258576 msgs/s (   63.1 MiB/s)  batch p50=  226.5us  p99=   455.6us
  rvisor Ring fetch   (WAL fdatasync)                             718647 msgs/s (  175.5 MiB/s)  batch p50=   80.5us  p99=   115.1us
  nats JS File pull   (sync_interval=always)                      174366 msgs/s (   42.6 MiB/s)  batch p50=  207.9us  p99=   451.0us
  [payload=256B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1954736 msgs/s (  477.2 MiB/s)  batch p50=  121.2us  p99=   270.0us
  nats Core PUB+SUB   (non-persistent, pipelined)                1357686 msgs/s (  331.5 MiB/s)  batch p50=  177.6us  p99=   279.9us
  nats JS Memory pub  (bounded stream, pipelined)                 563338 msgs/s (  137.5 MiB/s)  batch p50=  375.0us  p99=  1360.4us
  rvisor Ring append  (WAL buffered, durable=true)               1156713 msgs/s (  282.4 MiB/s)  batch p50=  208.2us  p99=   511.8us
  nats JS File pub    (default sync=2m, buffered)                 328323 msgs/s (   80.2 MiB/s)  batch p50=  694.2us  p99=  1396.0us
  rvisor Ring append  (WAL fdatasync, durable=true)                97380 msgs/s (   23.8 MiB/s)  batch p50= 1783.7us  p99=  5400.7us
  nats JS File pub    (sync_interval=always fsync)                   565 msgs/s (    0.1 MiB/s)  batch p50=443146.8us  p99=443146.8us
  rvisor Ring fetch   (mem, durable=false)                       2517160 msgs/s (  614.5 MiB/s)  batch p50=   93.9us  p99=   137.1us
  nats JS Memory pull (ack_policy=none)                           684436 msgs/s (  167.1 MiB/s)  batch p50=  362.7us  p99=   561.6us
  rvisor Ring fetch   (WAL buffered)                             2562236 msgs/s (  625.5 MiB/s)  batch p50=   94.6us  p99=   121.9us
  nats JS File pull   (default sync=2m)                           572202 msgs/s (  139.7 MiB/s)  batch p50=  375.2us  p99=   748.4us
  rvisor Ring fetch   (WAL fdatasync)                            2389208 msgs/s (  583.3 MiB/s)  batch p50=   94.1us  p99=   162.8us
  nats JS File pull   (sync_interval=always)                      498216 msgs/s (  121.6 MiB/s)  batch p50=  469.1us  p99=   469.1us
  [payload=256B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       3909820 msgs/s (  954.5 MiB/s)  batch p50=  220.4us  p99=   488.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                2428406 msgs/s (  592.9 MiB/s)  batch p50=  376.9us  p99=   513.1us
  nats JS Memory pub  (bounded stream, pipelined)                 845688 msgs/s (  206.5 MiB/s)  batch p50= 1030.9us  p99=  2016.4us
  rvisor Ring append  (WAL buffered, durable=true)               1596869 msgs/s (  389.9 MiB/s)  batch p50=  580.6us  p99=   919.5us
  nats JS File pub    (default sync=2m, buffered)                 433246 msgs/s (  105.8 MiB/s)  batch p50= 2145.3us  p99=  2885.5us
  rvisor Ring append  (WAL fdatasync, durable=true)               308597 msgs/s (   75.3 MiB/s)  batch p50= 2825.6us  p99=  5853.1us
  nats JS File pub    (sync_interval=always fsync)                   602 msgs/s (    0.1 MiB/s)  batch p50=1702213.5us  p99=1702213.5us
  rvisor Ring fetch   (mem, durable=false)                       5257004 msgs/s ( 1283.4 MiB/s)  batch p50=  147.2us  p99=   367.3us
  nats JS Memory pull (ack_policy=none)                          1123928 msgs/s (  274.4 MiB/s)  batch p50=  729.4us  p99=  2129.8us
  rvisor Ring fetch   (WAL buffered)                             5503213 msgs/s ( 1343.6 MiB/s)  batch p50=  139.3us  p99=   227.5us
  nats JS File pull   (default sync=2m)                           914021 msgs/s (  223.1 MiB/s)  batch p50=  797.5us  p99=  1254.1us
  rvisor Ring fetch   (WAL fdatasync)                            5603896 msgs/s ( 1368.1 MiB/s)  batch p50=  155.3us  p99=   239.1us
  nats JS File pull   (sync_interval=always)                      540888 msgs/s (  132.1 MiB/s)  batch p50= 1893.0us  p99=  1893.0us

--- [4A] Ring Append & Fetch (1024B) ---
  [payload=1024B, batch=64]
  rvisor Ring append  (mem, durable=false)                        511698 msgs/s (  499.7 MiB/s)  batch p50=  118.1us  p99=   247.1us
  nats Core PUB+SUB   (non-persistent, pipelined)                 419887 msgs/s (  410.0 MiB/s)  batch p50=  146.9us  p99=   233.3us
  nats JS Memory pub  (bounded stream, pipelined)                 235560 msgs/s (  230.0 MiB/s)  batch p50=  231.6us  p99=  1016.3us
  rvisor Ring append  (WAL buffered, durable=true)                305733 msgs/s (  298.6 MiB/s)  batch p50=  207.0us  p99=   364.0us
  nats JS File pub    (default sync=2m, buffered)                 162128 msgs/s (  158.3 MiB/s)  batch p50=  360.8us  p99=   978.9us
  rvisor Ring append  (WAL fdatasync, durable=true)                31242 msgs/s (   30.5 MiB/s)  batch p50= 1538.9us  p99=  4467.0us
  nats JS File pub    (sync_interval=always fsync)                   600 msgs/s (    0.6 MiB/s)  batch p50=87335.6us  p99=118361.7us
  rvisor Ring fetch   (mem, durable=false)                        630356 msgs/s (  615.6 MiB/s)  batch p50=   95.0us  p99=   204.0us
  nats JS Memory pull (ack_policy=none)                           252709 msgs/s (  246.8 MiB/s)  batch p50=  239.4us  p99=   489.0us
  rvisor Ring fetch   (WAL buffered)                              621750 msgs/s (  607.2 MiB/s)  batch p50=   94.6us  p99=   180.3us
  nats JS File pull   (default sync=2m)                           203144 msgs/s (  198.4 MiB/s)  batch p50=  267.2us  p99=   721.7us
  rvisor Ring fetch   (WAL fdatasync)                             597828 msgs/s (  583.8 MiB/s)  batch p50=  100.4us  p99=   149.4us
  nats JS File pull   (sync_interval=always)                      124271 msgs/s (  121.4 MiB/s)  batch p50=  391.9us  p99=   622.3us
  [payload=1024B, batch=256]
  rvisor Ring append  (mem, durable=false)                       1110710 msgs/s ( 1084.7 MiB/s)  batch p50=  206.8us  p99=   433.3us
  nats Core PUB+SUB   (non-persistent, pipelined)                 966354 msgs/s (  943.7 MiB/s)  batch p50=  236.1us  p99=   496.8us
  nats JS Memory pub  (bounded stream, pipelined)                 366289 msgs/s (  357.7 MiB/s)  batch p50=  611.3us  p99=  1522.5us
  rvisor Ring append  (WAL buffered, durable=true)                420062 msgs/s (  410.2 MiB/s)  batch p50=  597.9us  p99=   793.6us
  nats JS File pub    (default sync=2m, buffered)                 247607 msgs/s (  241.8 MiB/s)  batch p50=  917.7us  p99=  1705.3us
  rvisor Ring append  (WAL fdatasync, durable=true)                67988 msgs/s (   66.4 MiB/s)  batch p50= 3756.3us  p99=  6960.1us
  nats JS File pub    (sync_interval=always fsync)                   627 msgs/s (    0.6 MiB/s)  batch p50=389790.6us  p99=389790.6us
  rvisor Ring fetch   (mem, durable=false)                       1740578 msgs/s ( 1699.8 MiB/s)  batch p50=  130.5us  p99=   207.2us
  nats JS Memory pull (ack_policy=none)                           511903 msgs/s (  499.9 MiB/s)  batch p50=  455.7us  p99=   813.8us
  rvisor Ring fetch   (WAL buffered)                             1781155 msgs/s ( 1739.4 MiB/s)  batch p50=  130.3us  p99=   243.6us
  nats JS File pull   (default sync=2m)                           409548 msgs/s (  399.9 MiB/s)  batch p50=  438.5us  p99=  2411.0us
  rvisor Ring fetch   (WAL fdatasync)                            1651511 msgs/s ( 1612.8 MiB/s)  batch p50=  136.2us  p99=   214.1us
  nats JS File pull   (sync_interval=always)                      207408 msgs/s (  202.5 MiB/s)  batch p50=  631.9us  p99=   631.9us
  [payload=1024B, batch=1024]
  rvisor Ring append  (mem, durable=false)                       1470740 msgs/s ( 1436.3 MiB/s)  batch p50=  618.4us  p99=  1047.4us
  nats Core PUB+SUB   (non-persistent, pipelined)                1846383 msgs/s ( 1803.1 MiB/s)  batch p50=  472.4us  p99=   847.4us
  nats JS Memory pub  (bounded stream, pipelined)                 531573 msgs/s (  519.1 MiB/s)  batch p50= 1709.0us  p99=  2690.8us
  rvisor Ring append  (WAL buffered, durable=true)                441003 msgs/s (  430.7 MiB/s)  batch p50= 2207.7us  p99=  2716.3us
  nats JS File pub    (default sync=2m, buffered)                 318506 msgs/s (  311.0 MiB/s)  batch p50= 2852.5us  p99=  3859.3us
  rvisor Ring append  (WAL fdatasync, durable=true)               127534 msgs/s (  124.5 MiB/s)  batch p50= 7013.5us  p99= 15924.1us
  nats JS File pub    (sync_interval=always fsync)                   822 msgs/s (    0.8 MiB/s)  batch p50=1245689.5us  p99=1245689.5us
  rvisor Ring fetch   (mem, durable=false)                       2161508 msgs/s ( 2110.8 MiB/s)  batch p50=  342.9us  p99=   748.1us
  nats JS Memory pull (ack_policy=none)                           789418 msgs/s (  770.9 MiB/s)  batch p50= 1199.5us  p99=  2071.3us
  rvisor Ring fetch   (WAL buffered)                             2290304 msgs/s ( 2236.6 MiB/s)  batch p50=  339.6us  p99=   434.5us
  nats JS File pull   (default sync=2m)                           545243 msgs/s (  532.5 MiB/s)  batch p50= 1108.0us  p99=  3382.8us
  rvisor Ring fetch   (WAL fdatasync)                            2699828 msgs/s ( 2636.6 MiB/s)  batch p50=  326.9us  p99=   560.7us
  nats JS File pull   (sync_interval=always)                      337731 msgs/s (  329.8 MiB/s)  batch p50= 3031.6us  p99=  3031.6us

--- [4A] Ring Append & Fetch (4096B) ---
  [payload=4096B, batch=64]
  rvisor Ring append  (mem, durable=false)                        289856 msgs/s ( 1132.3 MiB/s)  batch p50=  197.7us  p99=   289.8us
  nats Core PUB+SUB   (non-persistent, pipelined)                 316226 msgs/s ( 1235.3 MiB/s)  batch p50=  194.7us  p99=   333.4us
  nats JS Memory pub  (bounded stream, pipelined)                 136585 msgs/s (  533.5 MiB/s)  batch p50=  371.6us  p99=  1229.9us
  rvisor Ring append  (WAL buffered, durable=true)                132111 msgs/s (  516.1 MiB/s)  batch p50=  423.8us  p99=   825.0us
  nats JS File pub    (default sync=2m, buffered)                  84832 msgs/s (  331.4 MiB/s)  batch p50=  656.6us  p99=  1652.6us
  rvisor Ring append  (WAL fdatasync, durable=true)                20992 msgs/s (   82.0 MiB/s)  batch p50= 2866.7us  p99=  4642.2us
  nats JS File pub    (sync_interval=always fsync)                   530 msgs/s (    2.1 MiB/s)  batch p50=115547.1us  p99=117173.6us
  rvisor Ring fetch   (mem, durable=false)                        468114 msgs/s ( 1828.6 MiB/s)  batch p50=  121.1us  p99=   250.8us
  nats JS Memory pull (ack_policy=none)                           163210 msgs/s (  637.5 MiB/s)  batch p50=  342.9us  p99=  1342.9us
  rvisor Ring fetch   (WAL buffered)                              485699 msgs/s ( 1897.3 MiB/s)  batch p50=  121.1us  p99=   202.7us
  nats JS File pull   (default sync=2m)                           122879 msgs/s (  480.0 MiB/s)  batch p50=  411.2us  p99=  2090.8us
  rvisor Ring fetch   (WAL fdatasync)                             320953 msgs/s ( 1253.7 MiB/s)  batch p50=  163.7us  p99=   352.7us
  nats JS File pull   (sync_interval=always)                       87935 msgs/s (  343.5 MiB/s)  batch p50=  523.5us  p99=   530.6us
  [payload=4096B, batch=256]
  rvisor Ring append  (mem, durable=false)                        297350 msgs/s ( 1161.5 MiB/s)  batch p50=  796.1us  p99=  1137.9us
  nats Core PUB+SUB   (non-persistent, pipelined)                 370066 msgs/s ( 1445.6 MiB/s)  batch p50=  530.7us  p99=  1399.8us
  nats JS Memory pub  (bounded stream, pipelined)                 134718 msgs/s (  526.2 MiB/s)  batch p50= 1594.1us  p99=  3197.0us
  rvisor Ring append  (WAL buffered, durable=true)                 95098 msgs/s (  371.5 MiB/s)  batch p50= 2634.2us  p99=  3342.1us
  nats JS File pub    (default sync=2m, buffered)                  98480 msgs/s (  384.7 MiB/s)  batch p50= 2225.7us  p99=  4206.4us
  rvisor Ring append  (WAL fdatasync, durable=true)                43357 msgs/s (  169.4 MiB/s)  batch p50= 5649.3us  p99=  7990.5us
  nats JS File pub    (sync_interval=always fsync)                   668 msgs/s (    2.6 MiB/s)  batch p50=373926.1us  p99=373926.1us
  rvisor Ring fetch   (mem, durable=false)                        371718 msgs/s ( 1452.0 MiB/s)  batch p50=  587.6us  p99=  1806.4us
  nats JS Memory pull (ack_policy=none)                           206282 msgs/s (  805.8 MiB/s)  batch p50= 1222.5us  p99=  1765.6us
  rvisor Ring fetch   (WAL buffered)                              622475 msgs/s ( 2431.5 MiB/s)  batch p50=  372.8us  p99=   496.8us
  nats JS File pull   (default sync=2m)                           139727 msgs/s (  545.8 MiB/s)  batch p50= 1110.9us  p99=  3548.9us
  rvisor Ring fetch   (WAL fdatasync)                             444829 msgs/s ( 1737.6 MiB/s)  batch p50=  496.2us  p99=  1393.5us
  nats JS File pull   (sync_interval=always)                      130550 msgs/s (  510.0 MiB/s)  batch p50=  899.8us  p99=   899.8us
  [payload=4096B, batch=1024]
  rvisor Ring append  (mem, durable=false)                        416581 msgs/s ( 1627.3 MiB/s)  batch p50= 2422.6us  p99=  2521.6us
  nats Core PUB+SUB   (non-persistent, pipelined)                 602567 msgs/s ( 2353.8 MiB/s)  batch p50= 1416.3us  p99=  2041.1us
  nats JS Memory pub  (bounded stream, pipelined)                 161094 msgs/s (  629.3 MiB/s)  batch p50= 6092.5us  p99=  7969.1us
  rvisor Ring append  (WAL buffered, durable=true)                110546 msgs/s (  431.8 MiB/s)  batch p50= 9293.4us  p99=  9620.9us
  nats JS File pub    (default sync=2m, buffered)                 189629 msgs/s (  740.7 MiB/s)  batch p50= 5053.1us  p99=  6214.2us
  rvisor Ring append  (WAL fdatasync, durable=true)                64473 msgs/s (  251.8 MiB/s)  batch p50=15848.7us  p99= 18790.9us
  nats JS File pub    (sync_interval=always fsync)                   500 msgs/s (    2.0 MiB/s)  batch p50=2049348.3us  p99=2049348.3us
  rvisor Ring fetch   (mem, durable=false)                        516624 msgs/s ( 2018.1 MiB/s)  batch p50= 1248.5us  p99=  2626.6us
  nats JS Memory pull (ack_policy=none)                           286678 msgs/s ( 1119.8 MiB/s)  batch p50= 3617.8us  p99=  4347.6us
  rvisor Ring fetch   (WAL buffered)                              526510 msgs/s ( 2056.7 MiB/s)  batch p50= 1165.7us  p99=  2419.5us
  nats JS File pull   (default sync=2m)                           278788 msgs/s ( 1089.0 MiB/s)  batch p50= 3182.4us  p99=  4131.1us
  rvisor Ring fetch   (WAL fdatasync)                             764455 msgs/s ( 2986.2 MiB/s)  batch p50= 1188.0us  p99=  1811.7us
  nats JS File pull   (sync_interval=always)                      138389 msgs/s (  540.6 MiB/s)  batch p50= 7399.2us  p99=  7399.2us

--- [4A-ref] rvisor Ring Pipelined-Batch Ceiling (durable=false, pipe=8) ---
  rvisor Ring append  (64B, B=1024, pipe=8, mem)                15899087 msgs/s (  970.4 MiB/s)  wave p50=  381.9us  p99=  1728.4us
  rvisor Ring append  (1024B, B=256, pipe=8, mem)                2563048 msgs/s ( 2503.0 MiB/s)  wave p50=  672.3us  p99=  1494.9us

--- [4B] Queue Single-Reader vs 4 Competing Readers + Ack (Memory) ---
  [payload=64B, batch=64, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   309439 msgs/s | put=   710538 (p50=  85.3us) | consume=   548163 (p50= 106.4us, p99=  189.5us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   204672 msgs/s | put=   632190 (p50= 105.8us) | consume=   302658 (p50= 184.5us, p99=  304.1us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   160036 msgs/s | put=   307447 (p50= 195.6us) | consume=   333781 (p50= 190.2us, p99=  280.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    95550 msgs/s | put=   267841 (p50= 207.3us) | consume=   148542 (p50= 399.7us, p99=  918.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   425607 msgs/s | put=   756154 (p50=  81.5us) | consume=   973611 (p50= 198.2us, p99= 3319.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   140378 msgs/s | put=   296235 (p50= 196.7us) | consume=   266813 (p50= 855.4us, p99= 1975.1us)
  [payload=64B, batch=256, total=16384 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   999573 msgs/s | put=  2750947 (p50=  86.9us) | consume=  1570065 (p50=  95.0us, p99=  195.8us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   717842 msgs/s | put=  2808009 (p50=  88.3us) | consume=   964376 (p50= 199.0us, p99=  259.5us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   304877 msgs/s | put=   549299 (p50= 377.2us) | consume=   685164 (p50= 346.3us, p99=  628.8us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   201556 msgs/s | put=   559696 (p50= 378.7us) | consume=   314989 (p50= 734.8us, p99= 1469.5us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=  1065266 msgs/s | put=  2774872 (p50=  88.5us) | consume=  1729040 (p50= 325.8us, p99= 4139.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   206742 msgs/s | put=   555015 (p50= 367.0us) | consume=   329469 (p50=2938.7us, p99= 4904.7us)
  [payload=1024B, batch=64, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   233137 msgs/s | put=   518310 (p50= 121.3us) | consume=   423734 (p50= 107.3us, p99=  214.2us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   197816 msgs/s | put=   639476 (p50=  95.6us) | consume=   286416 (p50= 200.4us, p99=  314.5us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   112495 msgs/s | put=   210105 (p50= 259.9us) | consume=   242146 (p50= 258.3us, p99=  332.0us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=    82982 msgs/s | put=   218657 (p50= 256.7us) | consume=   133737 (p50= 455.1us, p99=  997.0us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   334108 msgs/s | put=   619150 (p50=  99.4us) | consume=   725727 (p50= 293.3us, p99= 1488.3us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   113422 msgs/s | put=   206913 (p50= 272.7us) | consume=   251025 (p50= 889.7us, p99= 2191.7us)
  [payload=1024B, batch=256, total=8192 msgs]
  rvisor Queue 1-reader (single_reader=true, no-ack)     e2e=   524258 msgs/s | put=  1462080 (p50= 144.4us) | consume=   817327 (p50= 164.0us, p99=  484.7us)
  rvisor Queue 1-reader (multi-reader + explicit ack)    e2e=   463587 msgs/s | put=  1918804 (p50= 125.8us) | consume=   611271 (p50= 237.1us, p99=  385.4us)
  nats JS Limits 1-reader (ack_policy=none)              e2e=   209421 msgs/s | put=   353480 (p50= 590.3us) | consume=   513861 (p50= 435.4us, p99=  577.5us)
  nats JS WorkQueue 1-reader (ack_policy=explicit)       e2e=   149995 msgs/s | put=   346563 (p50= 591.4us) | consume=   264451 (p50= 880.1us, p99= 1480.4us)
  rvisor Queue 4-readers (competing + explicit ack)      e2e=   610759 msgs/s | put=  1817877 (p50= 131.6us) | consume=   919780 (p50= 403.9us, p99= 5513.8us)
  nats JS WorkQueue 4-readers (competing + +ACK)         e2e=   161081 msgs/s | put=   363769 (p50= 570.3us) | consume=   289097 (p50=3457.8us, p99= 4792.0us)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 55.73s
```
