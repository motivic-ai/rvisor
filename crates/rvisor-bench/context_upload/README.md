# Build-Context Upload Transport Benchmark

Python standard-library benchmark harness (Python 3.10+) comparing streamed tar upload (`PUT /v1/contexts/tar`, plain or `zstd` levels 1 and 3) against per-file content-addressed upload (`POST /v1/contexts/missing`, `PUT /v1/contexts/files`, `POST /v1/contexts/commit`, with and without an on-disk stat cache) for issue #1581.

No benchmark decision or result is recorded here yet.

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

Run the benchmark locally (spawns a fresh receiver and store per variant, connection mode, and repeat):

```sh
RVISOR_CONTEXT_SERVER_BIN=target/release/examples/serve-contexts \
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scale 0.01 --repeats 3 --run-dir ./ctx-run
```

Run against an already-running receiver on another host (`--repeats 1`, or acknowledge with `--store-is-fresh` because the harness cannot empty a remote store between runs):

```sh
PYTHONDONTWRITEBYTECODE=1 python3 crates/rvisor-bench/context_upload/run.py \
  --tree small --scale 0.05 --repeats 1 --server http://<host>:<port> --out ./results.json
```

All transport variants are compared in one invocation. On Python versions before 3.14 (where `compression.zstd` is absent), `tar/zstd-1` and `tar/zstd-3` are reported as unavailable with the reason and omitted from the table and JSON rows.

## Synthetic Trees and Scenarios

Generated deterministically from `--seed` using a hash-based counter stream (`hashlib.shake_128` and `hashlib.sha256`), fixed modes (`0o755` dirs, `0o644`/`0o755` files), and fixed whole-second mtimes (`1700000000`):

- `small`: 20,000 compressible source-like text files of 1 to 8 KiB in 400 directories (~78 MiB at `--scale 1.0`).
- `mixed`: 40 incompressible files of 4 to 64 MiB plus 2,000 compressible source-like files (~1.0 GiB at `--scale 1.0`).

Scenarios run in cumulative order for each `(variant, conn_mode)` against its own isolated receiver and store, with every upload executed in a fresh child Python process (nothing cached in memory between scenarios; only the on-disk stat cache persists for `digests/cache`):

1. `cold`: initial tree against an empty store.
2. `unchanged`: identical tree against the warm store.
3. `small_edit`: one seed-selected small file rewritten in place with a new size and mtime.
4. `mtimes`: every entry's mtime shifted by +100 s with no content change.
5. `middle_edit` (`mixed` only): 16 bytes flipped in the middle of one large file with length unchanged.
6. `front_grow` (`mixed` only): 16 bytes prepended to a different large file, increasing its length.

Each scenario runs both on a `fresh` TCP connection and on a `warm` keep-alive connection primed by an unrelated `POST /v1/contexts/missing` (`{"digests":[]}`) request. After every upload, the parent process fetches `GET /v1/contexts/<hex>/listing`, verifies every entry (`path`, `kind`, `mode`, `mtime`, `size`, `digest`, `target`) against the tree manifest, and asserts identical `context_id` across all variants for that tree state.

## Reported Numbers

Per-run JSON records and per-cell (`median`, `min`, `max` over repeats) summaries report:

- `context_id`: 64-hex `RVIM` context digest returned by the receiver.
- `manifest_tree_digest` / `listing_tree_digest`: SHA-256 over canonical sorted entry records on client manifest vs server listing.
- `manifest_file_digests_sha256` / `listing_file_digests_sha256`: SHA-256 over sorted `(path, blob_digest)` pairs on each side.
- `wire_bytes_sent` / `wire_bytes_received`: exact HTTP/1.1 bytes counted at the client socket (request/status lines, headers, chunk framing, and bodies) for the upload requests only.
- `requests`: HTTP requests issued by the upload (`1` for tar; `1` to `3+` for digests depending on whether `files` is needed and batching).
- `reconnects`: idle-closed keep-alive connections reopened by `wire.py`.
- `server_cpu_us`: receiver process CPU delta (`x-rvisor-cpu-us` on the upload's last response minus a baseline reading taken immediately before the upload). On `warm` connections the baseline comes from the warming `POST /v1/contexts/missing {"digests":[]}` request; on `fresh` connections it comes from a separate short-lived `Connection: close` probe of the same empty route so the upload's own socket stays cold.
- `store_put_bytes`: sum of `x-rvisor-store-put-bytes` across the upload's responses (bytes newly written to the receiver's blob store).
- `files_sent` / `file_bytes_sent`: regular files and logical file bytes transmitted in the upload body.
- `files_skipped` / `file_bytes_skipped`: regular files already present in the store (or deduplicated by identical digest within the upload) and not sent.
- `files_hashed`: regular files hashed by the client (0 for tar; drops on stat-cache hits for `digests/cache`).
- `total_wall_s` / `total_cpu_s`: client upload wall time (`time.perf_counter`) and process CPU time (`time.process_time`).
- `peak_rss_bytes`: upload child process peak resident set size (`resource.getrusage(RUSAGE_SELF).ru_maxrss`, normalized to bytes).

## Phase Timing Split and Limits

`PhaseTimer` is an exclusive stopwatch using `time.perf_counter()` (wall) and `time.process_time()` (CPU) that transitions monotonically among six phases (`walk`, `read`, `hash`, `compress`, `send`, `wait`). Because every interval from upload start to finish belongs to exactly one phase, the six phases telescope to `total_wall_s` and `total_cpu_s` within floating-point rounding (`< 0.1 ms` tolerance):

- `walk`: directory scan (`os.scandir`/`os.lstat`/`os.readlink`), sorting, and stat-cache load/lookup/save.
- `read`: opening files and reading file bytes from disk.
- `hash`: computing `rvisor-blob-v1` 64 KiB leaf SHA-256 digests (`digests` only; 0 for tar).
- `compress`: streaming `compression.zstd` compression and frame flush (`tar/zstd-*` only; 0 for `tar/none` and `digests`).
- `send`: HTTP/tar/files/JSON framing, TCP connect (on fresh connections), and socket writes (`sendall`).
- `wait`: reading the HTTP response status, headers, and body, and decoding response JSON.

What this split **cannot** separate:

- **Server processing overlapped with `send`**: because the receiver streams `PUT /v1/contexts/tar` and `PUT /v1/contexts/files` as bytes arrive, server-side zstd decompression, hashing, and disk writes exert TCP backpressure that blocks client `sendall`. That wall time appears in client `send`, while `wait` measures only the tail from the client's last socket write until the HTTP response arrives.
- **Page-cache hits vs disk I/O**: `walk` and `read` include kernel filesystem metadata and page-cache/disk latency.
- **Small framing glue**: Python loop overhead between switches stays in the active enclosing phase.
- **Shared-host contention**: when client and receiver run on one machine, their CPU and disk I/O share the same host.
