# Runtime workload scoreboard

Run the same single-threaded x86-64 Linux programs natively, under gVisor `runsc`, and through the Python `Sandbox.exec` entry point of a running rvisor stack. An optional Modal SDK adapter accepts an operator-provided app and image. The score is the tool’s guest-side result. The JSONL also includes end-to-end elapsed time, tool output, and failure details. The driver rotates provider order between trials.

On the Linux measurement host, create a work directory on the filesystem you want to test. Build tools with GCC, glibc static libraries, curl, make, xz and the Linux headers, and install a checksum-verified official gVisor distribution in `runtime/` (keep the sidecar binaries alongside `runsc`). The host needs systemd, a user manager, and passwordless sudo for `runsc`. Supply the guest image used by your rvisor stack, with `/bin/sleep`, `/bin/mkdir` and Python 3.12 at `/usr/local/bin/python3`. Run from the checked-out source directory.

```sh
work=$(mktemp -d /var/tmp/runtime-workloads.XXXXXXXX)
./build.sh "$work/tools"
tar -C "$work/tools" -czf "$work/bundle.tar.gz" 7zzs stream fio fio-stock io-check
mkdir -p "$work/runtime"
(cd "$work/runtime" && curl -fsSLO https://storage.googleapis.com/gvisor/releases/release/20261123.2/x86_64/gvisor.tar.zstd && curl -fsSLO https://storage.googleapis.com/gvisor/releases/release/20261123.2/x86_64/gvisor.tar.zstd.sha512 && sha512sum -c gvisor.tar.zstd.sha512 && tar --zstd -xf gvisor.tar.zstd)
PYTHONPATH=../../../python/src python3 bench.py --host-root "$work" \
  --bundle "$work/bundle.tar.gz" --runs 5 --out "$work/results.jsonl"
```

For a separate client, copy `bundle.tar.gz` to it, set `RVISOR_API_URL` and SDK credentials, and pass `--host user@server --host-root /absolute/server/work/dir`. The host and both SDKs must reach the same measured server. Add `--platforms native runsc rvisor modal --modal-app APP --modal-image IMAGE` for a four-platform private comparison. `--only` selects individual tool names.

- `7zip` runs upstream 7-Zip 23.01 `b 1 -mmt1 -md22` and records compression and decompression speed and ratings separately.
- `stream` runs the upstream STREAM copy, scale, add, and triad kernels over three 256 MiB double arrays. It checks that all arrays pass the program’s final numerical verification. Each sample is the program’s best rate across its timed iterations in decimal MB/s. Whether each array exceeds the last-level cache criterion depends on the machine. The latter is particularly relevant on large shared LLC servers.
- `fio_seq`, `fio_random`, and `fio_direct` use fio 3.39 `psync`, depth 1 and one worker. They write a fresh file and verify it by reading every byte with CRC32C. Sequential tests write 64 MiB in 128 KiB blocks. The random test writes 16 MiB in 4 KiB blocks and calls `fdatasync` every 64 writes. All request `fsync` at the end. Read rates describe the following verification pass. `invalidate=0` preserves caches. The direct variant requests `O_DIRECT` for both passes.
- `fio_stock` runs a 4 MiB capability test using the Linux build’s normal timerfd detection. The comparable fio binary selects the upstream `select` helper timer at compile time. Both builds disable SysV shared memory and use thread mode. The I/O engine and verification are identical.
- `direct_probe` checks `statfs`, an aligned 4 KiB `O_DIRECT` write and an offset-1 negative control. If unaligned I/O succeeds, the guest timing cannot establish Linux direct-I/O behavior. `posix_seq` separately times a 64 MiB buffered `pwrite` pass, one `fdatasync`, and two `pread` passes that compare every byte. The second follows `POSIX_FADV_DONTNEED`. `mincore` records resident pages before and after the hint, without touching the mapping. A hint does not guarantee eviction.

The runner creates one persistent 1-CPU, 2-GiB sandbox per guest provider. Native and runsc commands each run under systemd scopes with the same CPU quota and memory ceiling. Their files live in private directories on the measurement host’s chosen filesystem. `runsc --platform=systrap --network=none --overlay2=none` bind-mounts that filesystem at `/work`. SDK processes use a fresh working directory in the sandbox’s root image. The backing filesystem and what a successful sync guarantees are part of each result. These rows describe those filesystems and do not measure an attached durable block volume.

Run `python3 report.py "$work/results.jsonl"` to print the median and full between-trial range. The report marks a direct-I/O row unverified when the negative alignment control succeeds. `--platforms` selects output columns; the input can contain all four.

For a separate host block-I/O pass use `--only posix_seq --runs 3 --io-scopes scopes.json`. Native and runsc use dedicated system-level scopes with `IOAccounting=yes` and record their own cgroup. For SDK sandboxes supply a JSON dictionary mapping the platform name to a list of cgroup directory paths or glob patterns, each matching exactly one populated scope on the worker. Keep independent child and parent readings separate. The raw output records per-device cumulative Linux `io.stat` and direct PID `read_bytes`, `write_bytes` and `cancelled_write_bytes` before the workload, at return, and one second later. `null` under `io_stat` means the controller was unavailable on that cgroup. Logical and underlying block devices may both account for the same I/O.
