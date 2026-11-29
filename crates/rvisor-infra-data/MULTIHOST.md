# Multi-host request: `rvisor-infra-data` Raft vs NATS JetStream R3

Everything below the line is the request for the orchestrator, ready to paste into an issue under
the poster's own first line. The harness is [`tests/multihost.rs`](tests/multihost.rs). The same
driver run on one WSL2 host over loopback is in [`BENCHMARKS.md`](BENCHMARKS.md) ("Multi-Host
Harness: Loopback Baseline").

---

## What it measures

`rvisor-infra-data` as a 3-member Raft group, one member per machine (`--node-id`, `--raft-peer`,
`--durability fdatasync`), against a 3-server NATS JetStream cluster on the same three machines, in
the same run. NATS is Ubuntu's `nats-server` package (2.10.7) with `sync_interval: always` (an
fsync per write, its most durable setting) and file streams with `num_replicas: 3`. Every cell
starts a fresh group or cluster with empty disks, and the two systems never run at once.

- Leader-kill failover first, 5 trials: 4 writers on one counter and one ring, the driver has the
  leader's node kill its `rvisor-infra-data` process (SIGKILL), and audits that no acknowledged
  write was lost or applied twice. `failover_ms` runs from the kill to the first acknowledgement of
  a write sent after it, so it includes one write's latency on top of the gap. `max_ack_gap_ms` is
  the longest stretch with no acknowledgement at all. `counter_acked` and `counter_failed` bound
  the counter; the ring's per-sequence audit is the exact check.
- Then durable `CounterAdd`, durable `RingAppend` of 64 B and 1 KiB items (1 or 64 per call), and
  `Dict` get, each at 1 and 16 clients, 5 s per cell, 4 trials: calls/s, msgs/s, the number of
  successful calls (`samples`), p50 and p99 latency (nearest rank, so below 100 samples p99 is the
  slowest call), `NotLeader` redirects and outcome-unknown failures per cell.
- NATS counterparts: `RingAppend` is publish with ack (64 publishes in flight, then their acks).
  Both `Dict` reads are `DIRECT.GET` (what a KV client sends when the stream allows it), answered
  by one replica from its own store: `DictGetStale` asks through the stream leader's server, so
  the leader answers, and `DictGetReplica` spreads the clients over the three servers, against
  `FLAG_STALE_OK` on whichever member the client is on. NATS 2.10 has no atomic add and no
  linearizable read, so `CounterAdd` and the linearizable `Dict` get have no NATS cell.
- Round-trip time from the driver to each node.

Why NATS 2.10.7: it is the version in the Ubuntu 24.04 archive (signed by apt, one install line),
and the version behind every NATS number in this crate so far, the WSL2 baseline included. 2.12
added atomic batch publish and stream counters. The harness does not drive either, so on 2.12 the
same cells run and `CounterAdd` still has no NATS cell. A second run on 2.12 is optional (below).

## Shape

- 4 machines, x86-64, Ubuntu 24.04, not bare metal, no KVM or GPU: nodes 1, 2 and 3 with 2 vCPU
  each, and a driver (machine 4) with 4 vCPU, so that 16 client threads are not short of CPU in
  the read cells. 10 vCPU at once.
- Nodes 1, 2 and 3 each need a local NVMe disk (instance storage), ideally freshly formatted ext4
  and mounted `noatime`, with `DIR` on it. The driver needs no NVMe.
- One zone, one private subnet, all TCP open between the four machines (the servers listen on
  ephemeral ports), nothing open from outside.
- Time: with the defaults, the driver's run took 16 min 46 s on the loopback baseline host (a
  shared 32-thread host at load average 91-152; see `BENCHMARKS.md`). Node 1 runs the benchmark a
  second time after that, on its own (the `local` step, 2 trials instead of 4); that step was not
  timed separately. Before either comes the prelude: package and toolchain install and a release
  build, not timed on 2 vCPU. The `local` step is last, so a rental that ends early loses only it.
  Ask for 45 minutes per machine, and 60 for node 1 if that is possible.

## The script

Save the block below as `multihost.sh` on every machine and run it with **bash**, for example
`ROLE=node NODE=1 SELF_IP=10.0.0.11 IP1=... bash multihost.sh`. It is not a `sh` script: run under
`sh` (dash on Ubuntu) it prints `step=shell exit=1` and stops. It assumes:

- `HOME` is set and writable (rustup installs under it), and `sudo -n` works: no password and no
  terminal. The `sudo` step checks this first.
- Nothing is read from a terminal; every command gets `/dev/null` as its input.
- Variables, from the environment: `ROLE` (`node` or `driver`); `IP1`, `IP2` and `IP3` (the node
  machines' private addresses); `PORT` (one free port, the same on the three nodes); `DIR` (an
  existing directory: on a node, on the NVMe disk; on the driver, anywhere writable); `REF`
  (`main` once the pull request adding `tests/multihost.rs` has merged, until then
  `data-raft-multihost`). On a node also `NODE` (1, 2 or 3) and `SELF_IP` (that machine's own
  address, `IP$NODE`). `NATS` is optional (below).

Every step has a timeout and prints `step=<name> exit=<code>` with the status of the step's own
command (`PIPESTATUS`, not `tee`'s). A failed prelude step stops the script; the script exits 0
only if every step it ran did. Outputs go to `$DIR/<step>-nats<version>.txt`, so a second run on
another NATS version does not overwrite the first.

```bash
#!/bin/bash
[ -n "${BASH_VERSION:-}" ] || { echo "step=shell exit=1 (run this with bash)"; exit 1; }
set -u -o pipefail
for v in ROLE IP1 IP2 IP3 PORT DIR REF HOME; do
  [ -n "${!v:-}" ] || { echo "step=vars exit=1 ($v is not set)"; exit 1; }
done
case $ROLE in
  driver) ;;
  node) [ -n "${NODE:-}" ] && [ -n "${SELF_IP:-}" ] || { echo "step=vars exit=1 (NODE and SELF_IP)"; exit 1; } ;;
  *) echo "step=vars exit=1 (ROLE must be node or driver)"; exit 1 ;;
esac
NATS=${NATS:-2.10.7}
step() { local name=$1; shift; "$@" </dev/null; local rc=$?; echo "step=$name exit=$rc"; return $rc; }
logged() {
  local name=$1; shift
  "$@" </dev/null 2>&1 | tee "$DIR/$name-nats$NATS.txt"
  local rc=${PIPESTATUS[0]}; echo "step=$name exit=$rc"; return $rc
}
cd "$DIR" || exit 1

step sudo timeout 30 sudo -n true || exit 1
step apt timeout 900 sudo -n env DEBIAN_FRONTEND=noninteractive sh -c 'L="-o DPkg::Lock::Timeout=300"; apt-get $L update && apt-get $L install -y build-essential git curl nats-server && { systemctl disable --now nats-server || true; }' || exit 1
step rustup timeout 300 bash -o pipefail -c "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none" || exit 1
. "$HOME/.cargo/env"
[ -d rvisor ] || step clone timeout 300 git clone --depth 1 --branch "$REF" https://github.com/motivic-ai/rvisor || exit 1
cd rvisor || exit 1
git rev-parse HEAD
step toolchain timeout 600 rustup toolchain install || exit 1
step build timeout 2400 cargo test --release -p rvisor-infra-data --test multihost --no-run || exit 1
uname -r; lscpu | grep -E 'Model name|^CPU\(s\)'; free -g | head -2; nats-server --version; rustc --version

if [ "$ROLE" = node ] && [ "$NATS" != 2.10.7 ]; then
  U=https://github.com/nats-io/nats-server/releases/download/v$NATS
  N=nats-server-v$NATS-linux-amd64
  step nats timeout 300 bash -c "cd '$DIR' && curl -fsSLO $U/$N.tar.gz && curl -fsSLO $U/SHA256SUMS && sha256sum -c --ignore-missing SHA256SUMS && tar xzf $N.tar.gz" || exit 1
  export RVISOR_NATS_SERVER=$DIR/$N/nats-server
fi

T=(cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture)
fail=0
if [ "$ROLE" = node ]; then
  lsblk -d -o NAME,MODEL,SIZE,ROTA; findmnt -T "$DIR"
  rm -rf "$DIR/rvisor-bench"
  logged node env RVISOR_NODE_ID="$NODE" RVISOR_LISTEN="$SELF_IP:$PORT" RVISOR_DATA_DIR="$DIR/rvisor-bench" \
    timeout 3600 "${T[@]}" multihost_node || fail=1
  if [ "$NODE" = 1 ]; then
    logged local env TMPDIR="$DIR" RVISOR_BENCH_TRIALS=2 timeout 1800 "${T[@]}" multihost_local || fail=1
  fi
else
  logged driver env RVISOR_BENCH_NODES="1=$IP1:$PORT,2=$IP2:$PORT,3=$IP3:$PORT" \
    timeout 2700 "${T[@]}" multihost_driver || fail=1
fi
exit $fail
```

The package's own `nats-server` service is disabled so that nothing else runs on the machines; the
benchmark starts its own servers. Node 1 runs, after its node step, the same driver against three
local nodes on that machine with their disks on NVMe (`multihost_local`, 2 trials): the same disk
with no network in between.

`RVISOR_BENCH_RUN_MS`, `RVISOR_BENCH_TRIALS` and `RVISOR_BENCH_FAILOVER_TRIALS` change the time per
cell and the trial counts of the driver and local steps (defaults 5000, 4 and 5); the output's
second line prints the values used.

## Optional second run on NATS 2.12

Not tried by the harness's author. After the first run, run the script again on all four machines
with `NATS=2.12.15` added. Each node fetches the official release, checks it against the release's
`SHA256SUMS` and points the harness at it; the clone and the build are reused.

## Start order and exit status

The machines can start in any order. The driver waits up to 20 minutes for all three nodes and
reaches every node before it greets any. A node waits up to 30 minutes for the driver, then exits
on its own: 0 once the driver has finished, non-zero if the driver disconnects first, if no driver
connects within 30 minutes, if the driver goes quiet for 5 minutes, or if one of its servers died
without being told to.

The driver does not stop at a failed cell or failover trial: it prints `FAILED <cell>: <why>`,
stops that cell's servers and goes on. It exits 0 only if nothing failed, which means all of:

- every node has the same `nats-server` version, so every NATS cell ran;
- every cell had at least one successful call, and no server died under it;
- every failover trial killed the leader (confirmed by a linearizable read just before the kill),
  wrote again after it, and lost or duplicated nothing.

The last lines of the driver's output are `failures=<n>` and one `- FAILED` line per failure.
Every `step=` line therefore means what it says, on every machine. An agent that is itself
SIGKILLed (by `timeout` escalating, or the OOM killer) cannot stop its servers, so they are
orphaned. That is fine on machines that are torn down afterwards.

## What to post

- The driver's whole output (`driver-nats2.10.7.txt` and the script's own output), node 1's whole
  output (the script's, `node-nats2.10.7.txt`, `local-nats2.10.7.txt`), and the `step=` lines of
  nodes 2 and 3 (everything they printed if any step exited non-zero). The same again for a 2.12
  run. A successful run prints no address or hostname, but failure messages and the server log
  tails in them can include private IP addresses: redact those before posting.
- Machine sizes, the zone and placement arrangement, and the NVMe format and mount options.
