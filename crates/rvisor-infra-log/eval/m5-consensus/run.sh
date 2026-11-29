#!/usr/bin/env bash
set -euo pipefail

# One-command reproducible M5 consensus benchmark runner (Arm A vs Arm B vs Arm C).
# Usage:
#   ./crates/rvisor-infra-log/eval/m5-consensus/run.sh          # decision matrix (back-to-back, repeated for spread)
#   ./crates/rvisor-infra-log/eval/m5-consensus/run.sh --full   # complete 72-point single-shard + multi-shard matrix

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

MODE="${1:-decision}"
ARMS=(arm-a-custom arm-b-openraft arm-c-tikv-raft)

echo "=== Toolchain & Environment ==="
rustc --version
cargo --version
uname -srmo

echo "=== Building all three arms (--release) ==="
cargo build --release --workspace

if [[ "$MODE" == "--full" ]]; then
  echo "=== Single-shard matrix (72 points, 2.0s each) ==="
  for arm in "${ARMS[@]}"; do
    for dur in mem wal-write wal-fdatasync; do
      for batch in 64 256 1024 4096; do
        for conc in 1 8; do
          echo "--- $arm bench 1 $dur $batch $conc 2.0 ---"
          ./target/release/"$arm" bench 1 "$dur" "$batch" "$conc" 2.0
        done
      done
    done
  done

  echo "=== Multi-shard scaling (1, 4, 8, 16 shards, batch=1024, conc=8, 2.0s each) ==="
  for arm in "${ARMS[@]}"; do
    for dur in mem wal-write wal-fdatasync; do
      for shards in 1 4 8 16; do
        echo "--- $arm bench $shards $dur 1024 8 2.0 ---"
        ./target/release/"$arm" bench "$shards" "$dur" 1024 8 2.0
      done
    done
    for dur in mem wal-write wal-fdatasync; do
      echo "--- $arm bench 16 $dur 4096 8 2.0 ---"
      ./target/release/"$arm" bench 16 "$dur" 4096 8 2.0
    done
  done
else
  echo "=== Decision matrix (back-to-back across arms, repeated for spread) ==="
  echo "--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---"
  for trial in 1 2 3; do
    for arm in "${ARMS[@]}"; do
      echo "[trial=$trial] $arm bench 16 mem 1024 8 1.5"
      ./target/release/"$arm" bench 16 mem 1024 8 1.5
    done
  done

  echo "--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---"
  for trial in 1 2 3; do
    for arm in "${ARMS[@]}"; do
      echo "[trial=$trial] $arm bench 16 wal-write 1024 8 1.5"
      ./target/release/"$arm" bench 16 wal-write 1024 8 1.5
    done
  done

  echo "--- 16-shard (48 nodes) mem batch=4096 conc=8 (2 trials x 1.5s) ---"
  for trial in 1 2; do
    for arm in "${ARMS[@]}"; do
      echo "[trial=$trial] $arm bench 16 mem 4096 8 1.5"
      ./target/release/"$arm" bench 16 mem 4096 8 1.5
    done
  done

  echo "--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---"
  for trial in 1 2 3; do
    for arm in "${ARMS[@]}"; do
      echo "[trial=$trial] $arm bench 1 wal-fdatasync 1024 8 1.5"
      ./target/release/"$arm" bench 1 wal-fdatasync 1024 8 1.5
    done
  done
fi

echo "=== Leader-kill failover (3 trials wal-fdatasync per arm) ==="
for trial in 1 2 3; do
  for arm in "${ARMS[@]}"; do
    echo "[trial=$trial] $arm failover wal-fdatasync"
    ./target/release/"$arm" failover wal-fdatasync
  done
done

echo "=== Dynamic membership change (wal-write and wal-fdatasync per arm) ==="
for arm in "${ARMS[@]}"; do
  echo "$arm membership wal-write"
  ./target/release/"$arm" membership wal-write
  echo "$arm membership wal-fdatasync"
  ./target/release/"$arm" membership wal-fdatasync
done
