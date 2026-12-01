# Running the trusted CI coordinator

Use one global coordinator per repository. Run it under a process supervisor on a trusted host, with the existing Modal profile, credentials for GitHub runner administration and repository Actions-variable write access. The coordinator uses the `gh` session picked by `RVISOR_GH` (default `gh`). The gate only reads the nonsecret Unix timestamp in the Actions variable.

```sh
umask 077
uv run .github/modal/runners.py serve --repo motivic-ai/rvisor --app rvisor-ci-runners \
    --images "$HOME/.config/rvisor-ci/warm.json" --max-runners 8 --heartbeat --shards
```

After a successful global queue scan, the coordinator publishes `RVISOR_CI_HEARTBEAT` at most once a minute. A GitHub-hosted job checks that the timestamp is less than 180 seconds old before routing ordinary jobs to the default Modal provider. A missing, future, stale, or malformed heartbeat selects the configured Blacksmith matrix. An explicit `ci:modal` label or a Modal workflow dispatch still selects Modal. Queueing the hosted gate adds its scheduling latency to ordinary default-Modal runs. A coordinator failure just after publishing can send new jobs to Modal for the remainder of those three minutes. GitHub fixes a job's runner label when it queues that attempt.

The coordinator shares the hourly REST quota of its `gh` session (5,000 calls) with everything else that uses that session. Every 10 seconds a scan lists the workflow's pending, queued and in-progress runs and reads the provider variable. It reads a run's jobs while they are behind the hosted gate, once when both Linux jobs have left it, and once more each time a runner it started for that run ends. It reads an assigned job every 20 seconds. By that arithmetic, not a measurement, the steady cost with `RVISOR_CI_PROVIDER` set to `modal` and eight busy runners is about 3,000 calls an hour (scan 1,440, job reads 1,440, heartbeat 60), and a run with both Linux jobs past the gate adds nothing while it waits. On top of that come about 15 to 25 calls for each job started (registration, reads every 2 seconds until the runner is assigned, the shard offer, cleanup, one fresh listing), 360 an hour for each run that stays behind the gate or never shows both Linux jobs, 360 an hour for each further page of 100 open runs, and, when routing is by the `ci:modal` label instead of the provider variable, one pull request read per scan for each queued job. When GitHub refuses a call for the rate limit or answers 429, the coordinator makes no further call until the reset time GitHub reports, bounded to between five seconds and about an hour, or for a minute if it reports none; the heartbeat lapses meanwhile and new runs go to the hosted matrix.

When more jobs wait than `--max-runners` allows, the coordinator first reattaches to jobs already running on its runners, then starts the jobs of merge queue entries (a `merge_group` run or a `trunk-merge/` branch), then the rest. Inside each class the oldest job goes first, by the `created_at` GitHub reports for the job. An ordinary job that has waited 30 minutes is ordered with the merge queue entries: from then on no newer entry overtakes it, though it still waits behind older jobs. So a steady arrival of entries cannot hold an ordinary pull request back for ever. When ordinary jobs are already waiting longer than 30 minutes, entries queue behind them by age and the order is oldest first for everyone until the backlog drains. A re-run makes new jobs with a new time, so it joins the back of its class. A job without a time is taken first.

Each time a queued job is given a slot the log says which class it is and how long it waited (`Job <id>: ordinary job waited 412 s for a slot`). `python3 .github/modal/queue_wait.py < <coordinator log>` prints the count, median, 90th percentile and maximum by class.

A VM boots with little memory and is given more as it works, and the kernel sizes its machine-wide TCP memory limit (`net.ipv4.tcp_mem`) once, at boot: about 7 MiB on these VMs. A test that holds a few MiB in sockets then stalls or has its connections reset. `start.sh` and the shard set-up therefore set the limit to what a 4 GiB machine computes for itself (`92568 123424 185136` pages) before anything runs as the runner user.

Reattach or restart the coordinator to release or observe assigned JIT jobs after a short outage. For a lasting outage, the operator can remove `RVISOR_CI_PROVIDER`, then cancel the stranded ordinary run and re-run it with the hosted selection. An explicitly labelled pull request also needs a fresh unlabelled event (remove the label before the next push), since re-running retains the original event. Re-dispatch an explicitly requested Modal workflow with its Modal input disabled. Already executing native VMs can continue after the local supervisor disconnects.

Memory restores inherit the seed VM’s resource request and limit. Refresh the warm templates for both architectures when the runner resource shape changes. Refresh the seed and warm manifests on a schedule shorter than the seven-day memory snapshot lifetime. Keep the state and unpublished candidates private. The same checkout can produce replacement templates with:

```sh
uv run .github/modal/runners.py prepare --app rvisor-ci-runners --images "$state/images-next.json"
uv run .github/modal/warm.py --app rvisor-ci-runners --images "$state/images-next.json" --out "$state/warm-next.json"
mv "$state/warm-next.json" "$state/warm.json"
```

Both manifest paths for the final rename must be on the same filesystem. Refresh failure leaves the serving manifest in place. Active jobs retain the manifest they started with. Preserve the creation time when copying a warm manifest to the serving machine. The coordinator pauses its heartbeat after 25 days without a fresh manifest. Filesystem snapshots have a 30-day lifetime.
