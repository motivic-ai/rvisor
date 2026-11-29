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

- Durable `CounterAdd`, durable `RingAppend` of 64 B and 1 KiB items (1 or 64 per call), and `Dict`
  get, each at 1 and 16 clients, 2 s per cell, 3 trials: calls/s, msgs/s, p50 and p99 latency,
  `NotLeader` redirects and outcome-unknown failures per cell.
- NATS counterparts: `RingAppend` is publish with ack (64 publishes in flight, then their acks);
  the leader-local `Dict` get is `STREAM.MSG.GET` from the stream leader. NATS 2.10 has no atomic
  add and no linearizable read, so `CounterAdd` and the linearizable `Dict` get have no NATS cell.
- Leader-kill failover, 3 trials: 4 writers on one counter and one ring, the driver has the
  leader's node kill its `rvisor-infra-data` process (SIGKILL), measures the time to the next
  acknowledged write and audits that no acknowledged write was lost or applied twice.
- Round-trip time from the driver to each node.

## Shape

- 4 machines, x86-64, 2 vCPU each (8 vCPU at once), Ubuntu 24.04. Not bare metal; no KVM or GPU.
- Nodes 1, 2 and 3 each need a local NVMe disk (instance storage), ideally freshly formatted ext4
  and mounted `noatime`, with `DIR` on it. The driver (machine 4) needs no NVMe.
- One zone, one private subnet, all TCP open between the four machines (the servers listen on
  ephemeral ports), nothing open from outside.
- Time: the driver's benchmark took 5 minutes on the loopback baseline host, and node 1's
  same-machine baseline is the same benchmark again. The toolchain install and the release build
  come before that; their time on 2 vCPU was not measured. Allow about 45 minutes per machine.

## Common prelude (every machine)

Set `IP1`, `IP2` and `IP3` (the node machines' private addresses), `PORT` (one free port, the same
on the three nodes), `DIR` (on a node, a directory on the NVMe disk; on the driver, any writable
directory) and `REF` (`main` once the pull request adding `tests/multihost.rs` has merged, until
then `data-raft-multihost`).

```sh
set -o pipefail
cd "$DIR"
step() { name=$1; shift; "$@"; rc=$?; echo "step=$name exit=$rc"; return $rc; }
step apt timeout 600 sudo sh -c 'apt-get update && apt-get install -y build-essential git curl nats-server && (systemctl disable --now nats-server || true)'
step rustup timeout 300 sh -c "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none"
. "$HOME/.cargo/env"
step clone timeout 300 git clone --depth 1 --branch "$REF" https://github.com/motivic-ai/rvisor
cd rvisor && git rev-parse HEAD
step toolchain timeout 600 rustup toolchain install
step build timeout 2400 cargo test --release -p rvisor-infra-data --test multihost --no-run
uname -r; lscpu | grep -E 'Model name|^CPU\(s\)'; free -g | head -2; nats-server --version; rustc --version
```

The package's own `nats-server` service is disabled so that nothing else runs on the machines; the
benchmark starts its own servers.

## Node machines (n = 1, 2, 3), right after the prelude

```sh
lsblk -d -o NAME,MODEL,SIZE,ROTA; findmnt -T "$DIR"
RVISOR_NODE_ID=$n RVISOR_LISTEN=$IPn:$PORT RVISOR_DATA_DIR=$DIR/rvisor-bench \
  timeout 3600 cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_node 2>&1 | tee node$n.txt; echo "step=node exit=$?"
```

(`$IPn` is that machine's own private address.) On node 1 only, after the node step, run the same
driver against three local nodes on that machine, with their disks on NVMe:

```sh
TMPDIR=$DIR timeout 1800 cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_local 2>&1 | tee local.txt; echo "step=local exit=$?"
```

## Driver machine (machine 4), right after the prelude

```sh
RVISOR_BENCH_NODES=1=$IP1:$PORT,2=$IP2:$PORT,3=$IP3:$PORT \
  timeout 3000 cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_driver 2>&1 | tee driver.txt; echo "step=driver exit=$?"
```

## Start order and exit status

The machines can start in any order. The driver waits up to 20 minutes for all three nodes and
reaches every node before it greets any. A node waits up to 30 minutes for the driver, then exits
on its own: 0 once the driver has finished, non-zero if the driver disconnects first, if no driver
connects within 30 minutes, if the driver goes quiet for 5 minutes, or if one of its servers died
without being told to. The driver exits 0 only if every step ran and every failover trial wrote
again after the kill with nothing lost or duplicated. Every `step=` line therefore means what it
says, on every machine.

## What to post

- The driver's whole `driver.txt`, node 1's whole output (prelude, `node1.txt`, `local.txt`), and
  the `step=` lines of nodes 2 and 3 (everything they printed if any step exited non-zero). None
  of it contains an address or hostname.
- Machine sizes, the zone and placement arrangement, and the NVMe format and mount options.
