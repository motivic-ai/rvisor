# Serial sandbox create and retained idle memory

Run against an existing local stack with Python 3.10+ and its SDK in the client environment. Supply a rvisor image alias seeded from the same pinned Debian Python rootfs used by Modal, an existing Modal app, and explicit `RVISOR_API_URL` or `MODAL_SERVER_URL`. The guest only needs `/bin/sh`, `/bin/sleep` and writable `/tmp`. Each sandbox requests 1 CPU and 512 MiB by default.

```bash
bench=crates/rvisor-bench/serial_create
mkdir -p target/serial-create
for rep in 1 2 3; do
  modes=(rvisor-ready modal-handle rvisor-handle)
  if (( rep % 2 == 0 )); then modes=(rvisor-handle modal-handle rvisor-ready); fi
  for mode in "${modes[@]}"; do
    group=$RVISOR_RUNTIME_CGROUP
    if [[ $mode == modal-handle ]]; then group=$MODAL_RUNTIME_CGROUP; fi
    python "$bench/cohort.py" --platform "$mode" --rvisor-image "$RVISOR_IMAGE_ALIAS" \
      --modal-app "$LOCAL_MODAL_APP" --sizes 1,2,4,8 --loop create \
      --runtime-cgroup "$group" --sudo-observer --out "target/serial-create/$rep-$mode.jsonl"
  done
  for mode in rvisor-ready modal-handle; do
    python "$bench/cohort.py" --platform "$mode" --rvisor-image "$RVISOR_IMAGE_ALIAS" \
      --modal-app "$LOCAL_MODAL_APP" --sizes 8 --loop responsive \
      --out "target/serial-create/$rep-responsive-$mode.jsonl"
  done
done
python "$bench/report.py" target/serial-create/*.jsonl
```

The sampler runs on the client host unless `--ssh USER@HOST` is given. OpenSSH options can be supplied with repeated `--ssh-option NAME=VALUE`. Choose one quiet cgroup v2 parent containing the runtime's newly created per-sandbox groups. The parent must exist both before the first create and after the last termination. Omit `--runtime-cgroup` to measure only timings. Choose cohort sizes that fit the existing worker and workspace quotas.

Each trial uses one client process and retains the earlier sandboxes while increasing its cohort size. PID 1 writes an instance-specific marker then sleeps. A fresh guest exec reads and verifies that marker, captures stdout and stderr, and must exit 7. The source sandbox and the guest sleep both end after 600 seconds on Modal; the rvisor guest sleep also ends after 600 seconds. The driver terminates and waits for every returned sandbox handle in a finally block.

- **Create loop.** Time each serial SDK create batch, then independently check the new cohort’s guest responses. Throughput is the total sandbox count divided by summed batch wall time. Verification, idle observations and termination are outside the timed batches. `rvisor-ready` uses `wait_ready=True`; `rvisor-handle` uses `wait_ready=False`. An existing-app Modal create returns a handle while startup can continue asynchronously.
- **Responsive loop.** Require a validated guest exec before starting the next create. The throughput includes the first command, connection establishment by the SDK, and all waits. Handle-only rvisor probes poll placement status at 10 ms intervals before issuing a command.
- **Idle memory.** After verifying each cohort, wait the configured settling interval, default 0.5 s, then sample the parent’s `memory.current` and `memory.stat` and descendant process PSS three times 100 ms apart. Use the median at each cohort size and fit a least-squares line including the zero-sandbox intercept. Cgroup charge includes file cache and kernel allocations. PSS apportions shared resident pages and omits unmapped file cache. Each raw observation includes process counts, executable-level PSS, and a post-cleanup baseline.
- **Interpretation.** Report medians across trial-level rates and memory slopes, retaining the spread from the raw JSONL. A single serial client, an asynchronous handle response and a fully responsive sandbox answer different capacity questions. The tested retained cohort and the worker’s configured admission limits are separate from any concurrent or fleet maximum.

For an uninterrupted burst, set one cohort size and probe the final sandbox immediately after the last create returns. The example retains 32 sandboxes requesting 32 CPUs and 16 GiB in total. Check current worker reservations before using that size. Replace `rvisor-ready` with `rvisor-handle` or `modal-handle` to change the SDK return condition.

```bash
python "$bench/cohort.py" --platform rvisor-ready --rvisor-image "$RVISOR_IMAGE_ALIAS" \
  --sizes 32 --loop create --probe-last-first --out target/serial-create/burst.jsonl
python "$bench/report.py" target/serial-create/burst.jsonl
```

The burst report gives first and last quarter return rates, time from the first request until all handles return, time until the last-created sandbox returns a verified command, and the delay between those last two events. It then checks all remaining sandboxes serially and records the total time. These command receipts put upper bounds on guest readiness.

To compare two warden builds, start a disposable, idle single-worker stack whose launcher resolves a warden symlink for each sandbox. On the Linux client worker, export that stack's `RVISOR_API_URL`, API credentials, seeded image alias, initial `WARDEN_LINK`, `BASELINE_WARDEN`, and `CANDIDATE_WARDEN`. Use the following counterbalanced series from the checkout. Each invocation runs the same 32-sandbox create loop and finishes its cleanup before the next warden swap.

```bash
(
  set -euo pipefail
  [[ -L "$WARDEN_LINK" && -x "$BASELINE_WARDEN" && -x "$CANDIDATE_WARDEN" ]]
  original=$(readlink -f "$WARDEN_LINK")
  swap_dir=$(mktemp -d "$(dirname "$WARDEN_LINK")/.cohort-swap.XXXXXXXX")
  swap() {
    ln -s "$(readlink -f "$1")" "$swap_dir/next"
    mv -Tf "$swap_dir/next" "$WARDEN_LINK"
  }
  trap 'swap "$original"; rmdir "$swap_dir"' EXIT
  out=$(mktemp -d "${TMPDIR:-/tmp}/serial-create.XXXXXXXX")
  for pair in 1 2 3; do
    order=(baseline candidate)
    if (( pair % 2 == 0 )); then order=(candidate baseline); fi
    for variant in "${order[@]}"; do
      binary=$BASELINE_WARDEN
      if [[ $variant == candidate ]]; then binary=$CANDIDATE_WARDEN; fi
      swap "$binary"
      sha256sum "$WARDEN_LINK"
      python crates/rvisor-bench/serial_create/cohort.py \
        --platform rvisor-ready --rvisor-image "$RVISOR_IMAGE_ALIAS" \
        --sizes 32 --loop create --probe-last-first --out "$out/$variant-$pair.jsonl"
    done
  done
  for variant in baseline candidate; do
    python crates/rvisor-bench/serial_create/report.py "$out"/"$variant"-*.jsonl
  done
  echo "$out"
)
```
