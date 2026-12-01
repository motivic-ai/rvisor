# Running the trusted CI coordinator

Use one global coordinator per repository. Run it under a process supervisor on a trusted host, with the existing Modal profile, credentials for GitHub runner administration and repository Actions-variable write access. The coordinator uses the `gh` session picked by `RVISOR_GH` (default `gh`). The gate only reads the nonsecret Unix timestamp in the Actions variable.

```sh
umask 077
uv run .github/modal/runners.py serve --repo motivic-ai/rvisor --app rvisor-ci-runners \
    --images "$HOME/.config/rvisor-ci/warm.json" --max-runners 8 --heartbeat --shards
```

After a successful global queue scan, the coordinator publishes `RVISOR_CI_HEARTBEAT` at most once a minute. A GitHub-hosted job checks that the timestamp is less than 180 seconds old before routing ordinary jobs to the default Modal provider. A missing, future, stale, or malformed heartbeat selects the configured Blacksmith matrix. An explicit `ci:modal` label or a Modal workflow dispatch still selects Modal. Queueing the hosted gate adds its scheduling latency to ordinary default-Modal runs. A coordinator failure just after publishing can send new jobs to Modal for the remainder of those three minutes. GitHub fixes a job's runner label when it queues that attempt.

The coordinator shares the hourly REST quota of its `gh` session (5,000 calls) with everything else that uses that session. Every 10 seconds a scan lists the workflow's pending, queued and in-progress runs and reads the provider variable. It reads a run's jobs while they are behind the hosted gate, once when both Linux jobs have left it, and once more each time a runner it started for that run ends. It reads an assigned job every 20 seconds. By that arithmetic eight busy runners cost about 3,000 calls an hour, whatever the number of open runs. When GitHub refuses a call for the rate limit, the coordinator makes no further call until the reset time GitHub reports, or for a minute if it reports none; the heartbeat lapses meanwhile and new runs go to the hosted matrix.

Reattach or restart the coordinator to release or observe assigned JIT jobs after a short outage. For a lasting outage, the operator can remove `RVISOR_CI_PROVIDER`, then cancel the stranded ordinary run and re-run it with the hosted selection. An explicitly labelled pull request also needs a fresh unlabelled event (remove the label before the next push), since re-running retains the original event. Re-dispatch an explicitly requested Modal workflow with its Modal input disabled. Already executing native VMs can continue after the local supervisor disconnects.

Refresh the seed and warm manifests on a schedule shorter than the seven-day memory snapshot lifetime. Keep the state and unpublished candidates private. The same checkout can produce replacement templates with:

```sh
uv run .github/modal/runners.py prepare --app rvisor-ci-runners --images "$state/images-next.json"
uv run .github/modal/warm.py --app rvisor-ci-runners --images "$state/images-next.json" --out "$state/warm-next.json"
mv "$state/warm-next.json" "$state/warm.json"
```

Both manifest paths for the final rename must be on the same filesystem. Refresh failure leaves the serving manifest in place. Active jobs retain the manifest they started with. Preserve the creation time when copying a warm manifest to the serving machine. The coordinator pauses its heartbeat after 25 days without a fresh manifest. Filesystem snapshots have a 30-day lifetime.
