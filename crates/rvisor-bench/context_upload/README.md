# Build-Context Upload Transport Benchmark

Python standard-library benchmark harness (Python 3.10+) comparing streamed tar upload (`PUT /v1/contexts/tar`, plain or `zstd` levels 1 and 3) against per-file content-addressed upload (`POST /v1/contexts/missing`, `PUT /v1/contexts/files`, `POST /v1/contexts/commit`, with and without an on-disk stat cache) for issue #1581.

The first record (client and receiver on two machines, a local-directory store) is in [`../BENCHMARKS.md`](../BENCHMARKS.md) under "Build-context upload".

## Receiver Note

This harness drives storage's interim HTTP/1.1 receiver (`crates/rvisor-image/examples/serve-contexts/`), not a production control-plane API route. Build it once in release mode on Linux before running live measurements:

```sh
cargo build --release -p rvisor-image --example serve-contexts
```

## Commands

Run the unit tests (without a receiver, live receiver tests are skipped with a printed reason):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s crates/rvisor-bench/context_upload -p 'test_*.py' -v
```

Run the unit tests with the built receiver:

```sh
RVISOR_CONTEXT_SERVER_BIN=target/release/examples/serve-contexts \
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s crates/rvisor-bench/context_upload -p 'test_*.py' -v
```

Run locally (fresh receiver and store per variant, connection mode, and repeat):

```sh
RVISOR_CONTEXT_SERVER_BIN=target/release/examples/serve-contexts \
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scale 0.01 --repeats 3 --run-dir ./ctx-run
```

Run against a receiver on another machine with a fresh store per `(variant, conn_mode, repeat)` over a remote shell (`--remote-shell` is split with `shlex` and invoked with one shell command string; `--remote-bin` defaults to `RVISOR_CONTEXT_SERVER_BIN` if omitted):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scale 0.05 --repeats 3 \
  --remote-shell 'ssh -o BatchMode=yes <host>' \
  --remote-bin /path/to/serve-contexts \
  --remote-listen <remote-ip> --remote-dir /tmp/rvisor-ctx-remote \
  --out ./results.json
```

For each cell the remote command runs one small POSIX shell script: it makes a store with `mktemp -d` under `--remote-dir` (an absolute path), starts the receiver on it, and when its standard input ends (the cell is done, the harness was interrupted or killed, or the connection dropped) stops the receiver and removes that store. The harness itself removes nothing on the other machine. A receiver that has not reported a usable address (`listening=` followed by an IPv4 address or a bracketed IPv6 address, a colon and a port from 1 to 65535, which is what `serve-contexts` prints; a name is not accepted) within 60 s, or that exits or prints anything else first, is stopped and the run fails with one fixed message; what the other side prints is written to the cell's `server-*.log` in the run directory (kept only with `--run-dir`) and is never repeated in an error message.

Run a single cell against an already-running receiver (`--server` is refused whenever `repeats * len(variants) * len(conn_modes) > 1` unless `--store-is-fresh` is passed, because the harness cannot empty an external store between cells; with that flag the table's first line says `receiver=external(one store for every cell, declared fresh)`):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scale 0.05 --repeats 1 --variants tar/none --conn fresh \
  --server http://<host>:<port> --out ./results.json
```

Restrict the cumulative scenario list (`--scenarios`, e.g. `--scenarios cold` for first-upload comparisons; any repeat scenario requires `cold`) and/or pace outbound client socket writes to simulate a slower developer upload link (`--rate-limit-mbps <M>` in decimal Mbit/s, i.e. `M * 1_000_000 / 8` bytes/s):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scenarios cold --rate-limit-mbps 50 --repeats 3 \
  --remote-shell 'ssh -o BatchMode=yes <host>' \
  --remote-bin /path/to/serve-contexts \
  --remote-listen <remote-ip> --remote-dir /tmp/rvisor-ctx-remote \
  --out ./cold-50mbps.json
```

When `--rate-limit-mbps` is set, pacing applies only to outbound upload writes after connection warmup (not to `GET /listing` verification), charges pacing sleep to the `send` wall phase without adding client CPU, resets across idle `read`/`hash`/`wait` gaps so local work does not bank burst credit, and is recorded in the JSON output (`rate_limit_mbps`) and table header (`rate_limit=...Mbps`). It models outbound upload serialization bandwidth only, not link RTT, TCP congestion control, or packet loss.

All transport variants are compared in one invocation. On Python versions before 3.14 (where `compression.zstd` is absent), `tar/zstd-1` and `tar/zstd-3` are reported as unavailable with the reason and omitted from the table and JSON rows.

## Synthetic Trees and Scenarios

Generated deterministically from `--seed` using a hash-based counter stream (`hashlib.shake_128` and `hashlib.sha256`), fixed modes (`0o755` dirs, `0o644`/`0o755` files), and fixed whole-second mtimes (`1700000000`):

- `small`: 20,000 compressible source-like text files of 1 to 8 KiB in 400 directories (~78 MiB at `--scale 1.0`).
- `mixed`: 40 incompressible files of 4 to 64 MiB plus 2,000 compressible source-like files (~1.0 GiB at `--scale 1.0`).

After tree generation and after every restore or mutation, every file in the tree is read once unmeasured to prime the host page cache before any timed upload. Within each repeat `r` of `R`, the `(variant, conn_mode)` execution order rotates deterministically, starting at index `(r * max(1, count // R)) % count`: one further along each repeat when there are at least as many repeats as cells, and spread evenly over the cells when there are fewer (with three repeats of ten cells the starts are cells 0, 3 and 6). The order is recorded per repeat in `repeat_orders` in the JSON output. Each run record carries `unmeasured_wait_s`, the time slept before that upload (see below), which is in no timer.

Scenarios run in cumulative order for each `(variant, conn_mode)` against an isolated receiver and store in local and `--remote-shell` modes (whereas `--server` shares one external store unless run as a single cell), with every upload executed in a fresh child Python process (only the on-disk stat cache persists for `digests/cache`):

1. `cold`: initial tree against an empty store.
2. `unchanged`: identical tree against the warm store.
3. `small_edit`: one seed-selected small file rewritten in place with a new size and mtime.
4. `mtimes`: every entry's mtime shifted by +100 s with no content change.
5. `middle_edit` (`mixed` only): 16 bytes flipped in the middle of one large file with length unchanged.
6. `front_grow` (`mixed` only): 16 bytes prepended to a different large file, increasing its length.

Each scenario runs both on a `fresh` TCP connection and on a `warm` keep-alive connection primed by an unrelated `POST /v1/contexts/missing` (`{"digests":[]}`) request. Before every upload the harness sleeps, unmeasured, into the next wall-clock second: the stat cache trusts no file whose mtime or ctime falls in the second its scan began, so without the wait the `digests/cache` rows would hash or skip files by where the second boundary fell. A file edited in the same second as an upload is hashed once more on the next one; that case is not in the rows. After every upload, the parent process fetches `GET /v1/contexts/<hex>/listing`, verifies every entry (`path`, `kind`, `mode`, `mtime`, `size`, `digest`, `target`) against the tree manifest, and checks both the tree and file-digest fingerprints. For each scenario, all variants of one transport must return the same `context_id` across repeats and connection modes. Tar and digest uploads can produce different IDs for the same logical tree because the ID identifies the stored RVIM representation.

## Reported Numbers

Each JSON run and cell records the `context_id` for its variant and connection mode. Each run also records `manifest_tree_digest`/`listing_tree_digest` and `manifest_file_digests_sha256`/`listing_file_digests_sha256`. Runs and per-cell summaries (`median`, `min`, `max` over repeats) report `wire_bytes_sent`/`wire_bytes_received` (exact socket bytes for upload requests only), `requests`, `reconnects`, `server_cpu_us` (`x-rvisor-cpu-us` delta against a pre-upload warmup or `Connection: close` probe), `store_put_bytes` (sum of `x-rvisor-store-put-bytes`), `files_sent`/`file_bytes_sent`, `files_skipped`/`file_bytes_skipped`, `files_hashed`, `total_wall_s`/`total_cpu_s`, and `peak_rss_bytes`. For `--remote-shell`, JSON records only `"receiver": "remote"` and `"receiver_listen_kind"` (`"loopback"` or `"non-loopback"`), never the command or host name.

## Phase Timing Split and Limits

`PhaseTimer` is an exclusive stopwatch (`time.perf_counter` / `time.process_time`) across six phases (`walk`, `read`, `hash`, `compress`, `send`, `wait`) that telescope to `total_wall_s` and `total_cpu_s` within `< 0.1 ms`:

- `walk`: directory scan, sorting, and stat-cache load/lookup/save.
- `read`: opening files and reading file bytes from disk.
- `hash`: computing `rvisor-blob-v1` 64 KiB leaf SHA-256 digests (`digests` only).
- `compress`: streaming `compression.zstd` compression and flush (`tar/zstd-*` only).
- `send`: framing, TCP connect (on fresh connections), and socket writes (`sendall`).
- `wait`: reading HTTP response status, headers, body, and JSON decoding.

What this split **cannot** separate: server processing overlapped with client `send` via TCP backpressure, page-cache hits vs disk I/O, small Python loop glue, and shared-host contention when client and receiver share a machine.
