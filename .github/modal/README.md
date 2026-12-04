# Modal CI runners

> **Status (Issue #2830):** Automatic GitHub Actions CI is currently disabled (`.github/workflows/ci.yml` has been archived as `.github/workflows/ci.yml.old`, `.github/workflows/ci-coordinator.yml` is dormant, and Trunk Merge Queue is retired). Merges currently run through local two-machine release trains (`x86_64` + `arm64` Linux), while `.github/scripts/ci-plan.py` remains active for change-impact selection and this directory is retained as the reference Modal runner harness if GHA CI is re-enabled.

The Linux CI matrix uses native Ubuntu 24.04 Modal VMs by default while the repository coordinator is available. A supervisor with a Modal profile and a GitHub session with repository runner administration, Actions read, Variables read, and Pull requests read creates a just-in-time runner for each queued matrix job. Only its single-use GitHub configuration enters the VM. The supervisor keeps the credentials that can register runners. Run one supervisor per repository from a trusted checkout outside the build VMs. Publishing its heartbeat requires repository Actions-variable write access.

Prepare fresh filesystem snapshots from a trusted checkout before the first job. They contain the Actions runner, the checked-in Rust toolchain, both musl targets, and cargo-nextest. Each job restores a clean snapshot. Each VM requests two physical cores and 16 GiB, can burst to 12 cores and 32 GiB, and expires after 45 minutes. The x86 job requests the performance-sensitive pool. The arm64 job requests a native Arm image in the standard pool.

```sh
uv run .github/modal/runners.py prepare --images ~/.config/rvisor-ci/images.json
uv run .github/modal/runners.py serve --images ~/.config/rvisor-ci/images.json
```

Use a repository label named `ci:modal` on a pilot pull request before pushing its next commit, or select Modal when dispatching the CI workflow. Select `main_steps` on a dispatch to exercise doc tests and release scoreboards on a branch. To serve just one run, add `--run RUN_ID`. GitHub keeps the existing required check names. A custom label selects a runner. The supervisor verifies GitHub’s assigned runner ID against the intended job before releasing the worker process. Each runner accepts one job and the supervisor removes any remaining registration.

To route ordinary pull requests, merge-group jobs and main pushes to Modal, run a repository-wide supervisor with `--heartbeat` and set the GitHub repository Actions variable `RVISOR_CI_PROVIDER=modal`. A GitHub-hosted job selects the existing hosted Linux runners when the supervisor heartbeat is absent or was at least three minutes old when the run started. Explicitly labeled pilot PRs and dispatches retain their requested provider. [Coordinator deployment and freshness](coordinator.md) Clearing the variable routes subsequent ordinary runs to Blacksmith. Refresh the snapshots after changing the runner bootstrap or before their 30-day expiry. Use a private path for the snapshot manifest. Its contents are workspace-specific.

If the supervisor restarts, it can reattach to an assigned VM and release its worker. An unreleased worker exits after two minutes. A provisioning failure is retried up to three times per job while other jobs continue. If capacity or credentials are restored after that, cancel a still-queued run and use GitHub’s re-run action to get a fresh attempt.

### Compiled main snapshots

Use `warm.py` with the toolchain manifest to build a new pair of native caches from the public main branch. It runs the repository checks and compiles the workspace tests before requesting a filesystem and memory snapshot of each VM. Clippy uses its own Cargo target directory so switching between linting and compiling test binaries preserves each set of artifacts. The seed never registers as a GitHub runner. Before checkout, each fork refreshes Git’s cached file metadata so a filesystem restore preserves the modification times on unchanged source. Each fork checks out its assigned revision normally, restores the compiled target directory after checkout, and receives a new JIT registration. Cargo checks fingerprints for the revision it is about to build. Each fork has its own writable build directory.

```sh
uv run .github/modal/warm.py --images ~/.config/rvisor-ci/images.json --out ~/.config/rvisor-ci/warm.json
uv run .github/modal/runners.py serve --images ~/.config/rvisor-ci/warm.json
```

The default uses memory on x86-64 and the compiled filesystem on Arm64. In three repeats, median build preparation took 13.5s from memory versus 47.3s from disk on x86-64. The Arm64 ranges overlapped, with medians of 18.7s and 17.8s. Use `--restore memory` or `--restore filesystem` to force one mode on both architectures. [Measurements and reproduction](BENCHMARKS.md) After seven days Modal expires the memory snapshot and the supervisor can use its paired 30-day filesystem snapshot. Refresh from current main to pick up new dependencies, toolchains and workspace artifacts. Each seed is built without a PR checkout, job credentials or a registered listener. [Modal snapshot semantics](https://modal.com/docs/guide/sandbox-snapshots)

### Sharding an ordinary CI run

From a trusted checkout with a compiled main cache, prepare a snapshot of the reviewed public revision and replay its full-workspace pull request workload. Each restore runs on a separate native VM. Only the controller needs a Modal session. The replay uses the gate commands from the requested revision. The required GitHub check jobs continue to use the supervisor above.

```sh
REVISION=$(git rev-parse HEAD)
uv run .github/modal/shard_bench.py prepare --warm ~/.config/rvisor-ci/warm.json --templates ~/.config/rvisor-ci/shards.json --revision "$REVISION"
uv run .github/modal/shard_bench.py run --templates ~/.config/rvisor-ci/shards.json --widths 1 4 8 16 --split-worker --repeats 2
```

Width 1 runs the workspace and end-to-end tests in workflow order on one VM per architecture. Larger widths partition workspace tests by identity and allocate six additional VMs to the integration gates when `--split-worker` is set. Every trial checks the executed tests against an independent unpartitioned inventory and verifies all integration gates completed. Output includes elapsed seconds by architecture and total elapsed seconds across its runners. The Arm filesystem template expires after four hours. [Sharding measurements](BENCHMARKS.md#sharding-from-a-built-revision)

To use eight workspace partitions on ordinary GitHub jobs, start the supervisor from a trusted checkout with the compiled main manifest:

```sh
uv run .github/modal/runners.py serve --images ~/.config/rvisor-ci/warm.json --shards --heartbeat
```

Each existing architecture job receives one JIT registration. After checkout it can request a shard build if its plan selects the whole workspace, all integration gates, and no main-only steps. The supervisor resolves the candidate independently from the GitHub run and the repository’s public PR merge ref. The job compares that SHA to both GitHub’s check SHA and its actual checkout. A separate, credential-free VM fetches the public commit, runs the checks and fixture builds, compiles the tests, and publishes a per-job snapshot. Eight restored VMs run disjoint nextest partitions, and six more run the integration gates. The required check logs include the candidate, coverage digest, gate names and elapsed times. A failing shard fails the architecture job.

Selective plans, main-only workloads, a different workflow digest, and unavailable snapshots take the ordinary native job path. To accept an updated workflow, review the commands and gate coverage in `shard_bench.py` and update the digest in `live_shards.py` together. A controller restart during a build returns the interrupted check to its native steps. The running supervisor terminates its active guest VMs when GitHub ends the coordinator job. If the controller process is killed, detached guests may live until their 45-minute VM limit. The replacement supervisor sends the interrupted job to its native path. Each queue scan for pending work picks up an atomically refreshed manifest and retains the last valid one on a read or validation error. Jobs in progress keep their original templates. Omit `--shards` to use a single native VM for every job.
