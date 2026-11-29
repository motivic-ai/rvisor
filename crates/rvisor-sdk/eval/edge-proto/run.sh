#!/usr/bin/env bash
# Reproducible one-command evaluation runner for Issue #98:
#   Baseline (HTTP/1.1 + JSON) vs Candidate 1 (gRPC/HTTP2/Protobuf) vs Candidate 2 (RVRP binary frames)
#
# Usage:
#   ./run.sh                # full 3-trial run (conformance + build audit + Rust & Python benchmarks)
#   TRIALS=1 ./run.sh       # single-trial quick verification

set -euo pipefail
cd "$(dirname "$0")"

TRIALS="${TRIALS:-3}"
RUST_CALLS="${RUST_CALLS:-2000}"
RUST_FIXED_RATE="${RUST_FIXED_RATE:-5000}"
RUST_STREAM_CHUNKS="${RUST_STREAM_CHUNKS:-200}"
RUST_CONCURRENT="${RUST_CONCURRENT:-32}"

PY_CALLS="${PY_CALLS:-1000}"
PY_FIXED_RATE="${PY_FIXED_RATE:-2000}"
PY_STREAM_CHUNKS="${PY_STREAM_CHUNKS:-100}"
PY_CONCURRENT="${PY_CONCURRENT:-16}"

if [ ! -x ".venv/bin/python" ]; then
  echo "Creating local eval virtualenv (.venv) with grpcio, protobuf, grpcio-tools..."
  python3 -m venv .venv
  .venv/bin/pip install --quiet grpcio protobuf grpcio-tools
fi

echo "================================================================================"
echo "0. Environment & Toolchain"
echo "================================================================================"
echo "Date (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "Git commit: $(git rev-parse HEAD 2>/dev/null || echo unknown)"
echo "Kernel:     $(uname -srmo)"
echo "CPU:        $(lscpu | awk -F: '/Model name/{gsub(/^ +/,"",$2); print $2; exit}') ($(nproc) logical CPUs)"
echo "rustc:      $(rustc --version)"
echo "cargo:      $(cargo --version)"
echo "protoc:     $(protoc --version)"
echo "python3:    $(.venv/bin/python --version)"
echo "grpcio:     $(.venv/bin/python -c 'import grpc; print(grpc.__version__)')"
echo "protobuf:   $(.venv/bin/python -c 'import google.protobuf; print(google.protobuf.__version__)')"

echo ""
echo "================================================================================"
echo "1. Schema Codegen (single-source RVRP + protoc gRPC)"
echo "================================================================================"
cargo run --release --quiet -p rvrpc-codegen -- \
  --schema schema/rvisor_edge.toml \
  --rust-out cand-rvisor-rpc/src/generated.rs \
  --python-out python/generated/rvisor_edge_rvrpc.py
cargo fmt --all
.venv/bin/python -m grpc_tools.protoc -I proto \
  --python_out=python/generated \
  --grpc_python_out=python/generated \
  proto/rvisor_edge.proto
ls -la cand-rvisor-rpc/src/generated.rs python/generated/rvisor_edge_rvrpc.py \
  python/generated/rvisor_edge_pb2.py python/generated/rvisor_edge_pb2_grpc.py

echo ""
echo "================================================================================"
echo "2. Formatting, Clippy, and Crate Unit Tests"
echo "================================================================================"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --release --workspace

echo ""
echo "================================================================================"
echo "3. Build, Dependency, Proc-Macro, Binary-Size & Python Wheel Audit"
echo "================================================================================"
cargo build --release --workspace

if [ "${MEASURE_CLEAN_BUILD:-1}" = "1" ]; then
  echo "-- Clean from-scratch --release compile time per arm (offline, cached registry) --"
  _CLEAN_TD=""
  trap '[ -n "${_CLEAN_TD:-}" ] && rm -rf "$_CLEAN_TD"' EXIT
  for arm in baseline-http-json cand-rvisor-rpc cand-grpc; do
    _CLEAN_TD="$(mktemp -d "${TMPDIR:-/tmp}/rvisor-edge-clean-${arm}-$$-XXXXXX")"
    t0="$(date +%s%N)"
    cargo build --release --offline --quiet -p "$arm" --target-dir "$_CLEAN_TD"
    t1="$(date +%s%N)"
    rm -rf "$_CLEAN_TD"
    _CLEAN_TD=""
    ms="$(( (t1 - t0) / 1000000 ))"
    printf "  %-20s clean --release compile: %d.%03d s\n" "$arm" "$((ms / 1000))" "$((ms % 1000))"
  done
  trap - EXIT
fi

.venv/bin/python - <<'PY'
import json, os, shutil, subprocess, tempfile
from pathlib import Path

meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1"], text=True))
pkgs = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}

def audit_crate(name: str):
    root_id = next(p["id"] for p in meta["packages"] if p["name"] == name)
    seen = set()
    stack = [root_id]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for dep in nodes[cur]["deps"]:
            stack.append(dep["pkg"])
    seen.discard(root_id)
    ext = [pkgs[i] for i in seen if pkgs[i]["source"] is not None]
    proc_macros = sorted(
        p["name"] for p in ext
        if any("proc-macro" in t.get("kind", []) for t in p.get("targets", []))
    )
    bin_path = Path("target/release") / name
    raw_sz = bin_path.stat().st_size if bin_path.exists() else 0
    stripped_sz = 0
    if bin_path.exists():
        with tempfile.NamedTemporaryFile(delete=False) as tf:
            tmp = Path(tf.name)
        try:
            shutil.copy2(bin_path, tmp)
            subprocess.check_call(["strip", str(tmp)])
            stripped_sz = tmp.stat().st_size
        finally:
            tmp.unlink(missing_ok=True)
    print(f"{name:<20} | ext_crates={len(ext):<4} | proc_macros={len(proc_macros):<3} | raw_bin={raw_sz/1024/1024:.2f} MiB | stripped_bin={stripped_sz/1024/1024:.2f} MiB")
    if proc_macros:
        print(f"  proc-macro crates: {', '.join(proc_macros)}")

for c in ("baseline-http-json", "cand-grpc", "cand-rvisor-rpc"):
    audit_crate(c)

sp = Path(subprocess.check_output([".venv/bin/python", "-c", "import site; print(site.getsitepackages()[0])"], text=True).strip())
def dir_size(p: Path) -> int:
    if not p.exists():
        return 0
    return sum(f.stat().st_size for f in p.rglob("*") if f.is_file())

grpc_bytes = dir_size(sp / "grpc")
pb_bytes = dir_size(sp / "google")
tools_bytes = dir_size(sp / "grpc_tools")
print(f"Python runtime deps  | cand-grpc: {(grpc_bytes+pb_bytes)/1024/1024:.2f} MiB (grpc={grpc_bytes/1024/1024:.2f} MiB + protobuf={pb_bytes/1024/1024:.2f} MiB; +grpc_tools={tools_bytes/1024/1024:.2f} MiB build-only)")
print(f"Python runtime deps  | cand-rvisor-rpc: 0.00 MiB (pure Python stdlib, 0 wheels)")
PY

echo ""
echo "================================================================================"
echo "4. Shared 11-Property Conformance Suite (Rust + Python, BOTH candidates)"
echo "================================================================================"
./target/release/edge-proto-conformance
.venv/bin/python python/conformance_python.py

echo ""
echo "================================================================================"
echo "5. Back-to-Back Release Benchmarks ($TRIALS trials, Rust + Python, Plain + TLS 1.3)"
echo "================================================================================"
for trial in $(seq 1 "$TRIALS"); do
  echo ""
  echo "#################### TRIAL $trial / $TRIALS ####################"
  echo "--- Rust: baseline-http-json (plaintext) ---"
  ./target/release/baseline-http-json bench \
    --calls "$RUST_CALLS" --fixed-rate "$RUST_FIXED_RATE" \
    --stream-chunks "$RUST_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$RUST_CONCURRENT"

  echo "--- Rust: cand-grpc (plaintext h2c) ---"
  ./target/release/cand-grpc bench \
    --calls "$RUST_CALLS" --fixed-rate "$RUST_FIXED_RATE" \
    --stream-chunks "$RUST_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$RUST_CONCURRENT"

  echo "--- Rust: cand-grpc (TLS 1.3 ring) ---"
  ./target/release/cand-grpc bench --tls \
    --calls "$RUST_CALLS" --fixed-rate "$RUST_FIXED_RATE" \
    --stream-chunks "$RUST_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$RUST_CONCURRENT"

  echo "--- Rust: cand-rvisor-rpc (plaintext) ---"
  ./target/release/cand-rvisor-rpc bench \
    --calls "$RUST_CALLS" --fixed-rate "$RUST_FIXED_RATE" \
    --stream-chunks "$RUST_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$RUST_CONCURRENT"

  echo "--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---"
  ./target/release/cand-rvisor-rpc bench --tls \
    --calls "$RUST_CALLS" --fixed-rate "$RUST_FIXED_RATE" \
    --stream-chunks "$RUST_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$RUST_CONCURRENT"

  echo "--- Python: all 3 arms (plaintext) ---"
  .venv/bin/python python/bench_python.py \
    --calls "$PY_CALLS" --fixed-rate "$PY_FIXED_RATE" \
    --stream-chunks "$PY_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$PY_CONCURRENT"

  echo "--- Python: cand-grpc & cand-rvisor-rpc (TLS 1.3) ---"
  .venv/bin/python python/bench_python.py --tls \
    --calls "$PY_CALLS" --fixed-rate "$PY_FIXED_RATE" \
    --stream-chunks "$PY_STREAM_CHUNKS" --chunk-bytes 1024 --concurrent-streams "$PY_CONCURRENT"
done

echo ""
echo "ALL CHECKS, CONFORMANCE, AND $TRIALS BENCHMARK TRIALS COMPLETED SUCCESSFULLY."
