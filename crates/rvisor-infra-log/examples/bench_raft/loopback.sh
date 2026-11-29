#!/usr/bin/env bash
# Runs the multi-host bench_raft commands as 3 processes on 127.0.0.1:
# nodes 2 and 3 serve, node 1 serves and drives. Ports are picked free here.
# LATE_NODE_S=<secs> starts node 3 that much later (start-order check).
set -euo pipefail
cd "$(dirname "$0")/../../../.."

cargo build --release -p rvisor-infra-log --example bench_raft
bin=target/release/examples/bench_raft

work=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-bench-raft-loopback.XXXXXX")
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait
    rm -rf "$work"
}
trap cleanup EXIT

ports=$(python3 -c '
import socket
socks = [socket.socket() for _ in range(3)]
for s in socks: s.bind(("127.0.0.1", 0))
print(*(s.getsockname()[1] for s in socks))')
read -r p1 p2 p3 <<<"$ports"
peers="1=127.0.0.1:$p1,2=127.0.0.1:$p2,3=127.0.0.1:$p3"

RVISOR_NODE_ID=2 RVISOR_LISTEN="127.0.0.1:$p2" RVISOR_DATA_DIR="$work/n2" "$bin" &
pids+=($!)
(sleep "${LATE_NODE_S:-0}"; RVISOR_NODE_ID=3 RVISOR_LISTEN="127.0.0.1:$p3" \
    RVISOR_DATA_DIR="$work/n3" exec "$bin") &
pids+=($!)
RVISOR_NODE_ID=1 RVISOR_LISTEN="127.0.0.1:$p1" RVISOR_DATA_DIR="$work/n1" \
    RVISOR_RAFT_PEERS="$peers" "$bin"
rc=0
for pid in "${pids[@]}"; do wait "$pid" || rc=1; done
pids=()
exit "$rc"
