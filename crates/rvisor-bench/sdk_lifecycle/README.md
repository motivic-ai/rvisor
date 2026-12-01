# Python SDK sandbox lifecycle

This benchmark runs both Python SDKs from one client machine against existing local stacks. Each sample creates a fresh sandbox with one CPU and 512 MiB of memory, forks a memory snapshot, terminates the source, restores, and terminates the restored sandbox. Each SDK client runs in a fresh process. Setup and app lookup occur before the first timer.

## Run

Use an environment with Python 3.10 or newer, the rvisor SDK from this checkout (`python -m pip install -e ./python`), and a Modal SDK supporting `_experimental_snapshot` and `_experimental_from_snapshot` (tested interface from Modal 1.6.1). Start release-mode stacks and configure SDK credentials and API tunnels as for ordinary SDK use. The command uses `RVISOR_API_URL` over HTTP(S) and `MODAL_SERVER_URL` for the Modal local stack. Supply an existing Modal app.

Seed the rvisor alias from the same architecture and registry digest that Modal uses. The default is the pinned `python:3.12-slim` reference below. Both sandboxes must have `/usr/local/bin/python3` and a writable `/root`. Warm both image caches before a warm-image comparison. Resolution and materialization of an uncached image can dominate create time.

From the repository root, run

```sh
python crates/rvisor-bench/sdk_lifecycle/bench.py \
  --platform both --runs 5 --measurement timing \
  --rvisor-image "$RVISOR_IMAGE_ALIAS" \
  --modal-image python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159 \
  --modal-app "$LOCAL_MODAL_APP" --out target/sdk-lifecycle.jsonl
```

The CLI also accepts `--platform rvisor` or `--platform modal`. It rotates the platform order on alternate repetitions. Capture paths must be new files. A run stops on the first failure, preserves phase rows and object identifiers already returned by the SDKs, and attempts to terminate both sandboxes and delete the rvisor snapshot by manifest digest. Modal 1.6.1 exposes no delete method on its memory snapshot handle. The local Modal stack manages its retention.

## Create through first exec

For SDK create + exec latency, add `--scenario create-exec` to the same command and choose a fresh `--out` path. The sandbox runs `/bin/sleep 180` as PID 1. One continuous `create_exec` timer starts before the SDK create call and ends after a guest `/bin/sh` command has returned verified stdout, stderr and exit status 7. The command uses shell builtins to print a fresh random marker. The next phase, `terminate`, includes termination and wait. Both providers use the same image, command, CPU and memory limits. Modal uses ordinary sandbox creation for this scenario. The default `--scenario lifecycle` runs the memory and filesystem checks below.

## Optional server resources

Use `--measurement both` for an ungated timing run and a second, phase-gated resource run per repetition. Use `--measurement resources` for the second pass alone. For either option add `--cgroups path/to/scopes.json` to the same command. The observer runs on the client host by default. Set `--ssh "$WORKER_HOST"` to run it on a Linux server. It streams its Python source to the SSH command and leaves no files there. Standard SSH configuration applies. An existing master socket can be selected with `--ssh-option "ControlPath=$SOCKET"`. Add `--observer-sudo` for noninteractive sudo when the observer needs permission to read process PSS.

Provide named absolute cgroup v2 directories from the measured host. Within each platform, the roots must be distinct and disjoint because parent counters include descendant usage. Use a common parent containing the sandbox groups that are dynamically created and removed. Keep services from unrelated workloads outside the supplied roots. For example

```json
{
  "rvisor": {
    "scopes": {
      "control": "/sys/fs/cgroup/local-rvisor-control",
      "runtime": "/sys/fs/cgroup/local-rvisor-worker-and-sandboxes"
    },
    "pss": "runtime"
  },
  "modal": {
    "scopes": {
      "worker": "/sys/fs/cgroup/local-modal-worker",
      "runtime": "/sys/fs/cgroup/local-modal-sandboxes"
    },
    "pss": "runtime"
  }
}
```

The `pss` field optionally selects one scope for process sampling. Include every control-plane service whose CPU should contribute to the reported server total. Omitting a scope excludes its costs. Deltas include concurrent background activity in the selected roots.

## Phases and units

| Phase | Completion condition |
|---|---|
| `create` | The SDK returns the sandbox handle. rvisor requests `wait_ready=True`; Modal may return before the guest can respond. |
| `ready_proof` | PID 1 hashes its in-memory 32 MiB of random bytes and secret, then echoes a fresh nonce. |
| `exec` | A new guest Python process writes a random file marker. The client checks stdout, stderr, and exit status 7. |
| `snapshot` | The SDK returns a forked memory snapshot handle. |
| `terminate_source` | The source sandbox terminates and its SDK wait completes. |
| `restore` | The SDK returns the restored sandbox handle. |
| `restored_proof` | PID 1 answers a new nonce with the original secret digest and page checksum. |
| `restored_exec` | A new process reads and verifies the original file marker, prints to both streams and exits 7. |
| `terminate_restored` | Termination and SDK wait complete. |

Add `create` and `ready_proof` **within each sample** when comparing time until the guest responds. The JSONL includes individual samples and the client environment. The terminal report shows medians and the observed wall-time range from complete runs. Read an existing result with

```sh
python crates/rvisor-bench/sdk_lifecycle/bench.py --report target/sdk-lifecycle.jsonl
```

- Wall time uses a monotonic clock in milliseconds. CPU uses core-milliseconds, so two fully occupied cores for 10 ms consume 20 core-ms. Client RSS is the high-water mark for the fresh client process up through that phase, in MiB.
- In resource runs the observer arms before the SDK operation and reads counters after it completes. Its window includes the control round trips and is recorded as `observer_window_ms`. Use the separate ungated runs for latency.
- Cgroup CPU comes from deltas in `cpu.stat`. Memory comes from `memory.current`. The total peak sums all configured roots at each observation. The peak above start subtracts that phase's initial total. Samples target an 8 ms poll after each memory scan, with process PSS sampled after at least 12 ms. The raw sample count and maximum gap bound the interpretation of short peaks.
- Per-executable PSS sums resident memory proportionally across processes in the selected subtree. Their individual sampled peaks may occur at different times. Permission denials are counted. Cgroup memory also includes page cache and kernel charges.

## Interactive shell

Compare two optimized CLI binaries against the same API and warmed image using a real 80×24 PTY.

```sh
python crates/rvisor-bench/sdk_lifecycle/shell_tti.py \
  --candidate "$CANDIDATE_RVISOR" --baseline "$BASELINE_RVISOR" \
  --image "$RVISOR_IMAGE_ALIAS" --runs 20 --prompt '# ' --out target/shell-tti.jsonl
```

Both binaries run `rvisor shell --image <alias>` by default. Supply the literal prompt the image emits. For an image with Bash, append `--prompt 'READY> ' --set-ps1 --guest /bin/bash --noprofile --norc -i` for a distinctive marker. Extra shell options can be passed with `--shell-arg=VALUE`.

Each repetition runs both binaries and reverses their order from the previous repetition. TTI starts immediately before the child's exec syscall and ends when the client observes the prompt bytes. The harness then sends `exit 7`; exit time covers the write through the CLI's exit, which must return 7. The JSONL records binary digests and milliseconds for every trial.
