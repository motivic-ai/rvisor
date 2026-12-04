#!/usr/bin/env bash
# demo_cli.sh: Pure-CLI end-to-end operator walkthrough using ONLY the `rvisor` binary.
#
# Usage:
#   source /path/to/local-stack.env
#   RVISOR_BIN=./target/release/rvisor bash examples/fleet_ops/demo_cli.sh
set -euo pipefail

RVISOR="${RVISOR_BIN:-rvisor}"
TAG="$(date +%s)-$$"

if ! command -v "$RVISOR" >/dev/null 2>&1 && [ ! -x "$RVISOR" ]; then
  echo "error: rvisor binary not found (set RVISOR_BIN=/path/to/rvisor or add target/release to PATH)" >&2
  exit 1
fi
if [ -z "${RVISOR_API_URL:-}" ]; then
  echo "error: RVISOR_API_URL is not set (source the --env-file written by 'rvisor local up')" >&2
  exit 1
fi

SPEC_ARGS=()
if [ -n "${RVISOR_SHELL_SPEC_DIGEST:-}" ]; then
  SPEC_ARGS=(--spec-digest "$RVISOR_SHELL_SPEC_DIGEST")
elif [ -n "${RVISOR_SPEC_DIGEST:-}" ]; then
  SPEC_ARGS=(--spec-digest "$RVISOR_SPEC_DIGEST")
fi

# Extract a JSON string field without requiring jq.
json_str() {
  python3 -c 'import json,sys; d=json.load(sys.stdin); cur=d
for k in sys.argv[1].split("."):
    cur = cur[int(k)] if isinstance(cur, list) else cur[k]
print(cur)' "$1"
}

SB_IDS=()
SNAP_DIGESTS=()
ALIAS_NAME="cli-demo-${TAG}"
FN_NAME="cli-fn-${TAG}"
CRON_NAME="cli-cron-${TAG}"
WF_NAME="cli-wf-${TAG}"

cleanup() {
  set +e
  "$RVISOR" alias delete "$ALIAS_NAME" >/dev/null 2>&1 || true
  "$RVISOR" cron rm "$CRON_NAME" >/dev/null 2>&1 || true
  "$RVISOR" workflow delete "$WF_NAME" >/dev/null 2>&1 || true
  "$RVISOR" function rm "$FN_NAME" >/dev/null 2>&1 || true
  for id in "${SB_IDS[@]:-}"; do
    [ -n "$id" ] && "$RVISOR" terminate "$id" >/dev/null 2>&1 || true
  done
  for dig in "${SNAP_DIGESTS[@]:-}"; do
    [ -n "$dig" ] && "$RVISOR" snapshot delete "$dig" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

echo "=== 1. Control-plane health, version, workers & machine registry ==="
"$RVISOR" health
"$RVISOR" version
"$RVISOR" workers
"$RVISOR" machines ls | head -n 12

echo ""
echo "=== 2. Create sandbox, exec inside guest, and read output ==="
SB_JSON=$("$RVISOR" --json create --tier on-demand --wait-ready "${SPEC_ARGS[@]}")
SB_ID=$(printf '%s' "$SB_JSON" | json_str job_id)
SB_IDS+=("$SB_ID")
echo "Created sandbox: $SB_ID"
"$RVISOR" get "$SB_ID"
"$RVISOR" exec "$SB_ID" -- /bin/sh -c "echo cli-state-${TAG} > /tmp/cli.txt && cat /tmp/cli.txt"
"$RVISOR" output "$SB_ID" | head -n 5 || true

echo ""
echo "=== 3. Snapshot (fork), Clone, and live Fork ==="
SNAP_JSON=$("$RVISOR" --json snapshot "$SB_ID" --mode fork)
SNAP_DIG=$(printf '%s' "$SNAP_JSON" | json_str manifest_digest)
SNAP_DIGESTS+=("$SNAP_DIG")
echo "Fork snapshot manifest: $SNAP_DIG"

CLONE_JSON=$("$RVISOR" --json clone --manifest-digest "$SNAP_DIG" --tier spot --wait-ready)
CLONE_ID=$(printf '%s' "$CLONE_JSON" | json_str job_id)
SB_IDS+=("$CLONE_ID")
echo "Cloned sandbox: $CLONE_ID"
"$RVISOR" exec "$CLONE_ID" -- /bin/sh -c "cat /tmp/cli.txt"

FORK_JSON=$("$RVISOR" --json fork "$SB_ID" --tier spot --wait-ready)
FORK_ID=$(printf '%s' "$FORK_JSON" | json_str job_id)
SB_IDS+=("$FORK_ID")
echo "Forked sandbox: $FORK_ID"

echo ""
echo "=== 4. Stop snapshot -> Resume (same job_id) ==="
STOP_JSON=$("$RVISOR" --json snapshot "$CLONE_ID" --mode stop)
STOP_DIG=$(printf '%s' "$STOP_JSON" | json_str manifest_digest)
SNAP_DIGESTS+=("$STOP_DIG")
"$RVISOR" resume "$CLONE_ID" --tier on-demand --wait-ready
"$RVISOR" exec "$CLONE_ID" -- /bin/sh -c "cat /tmp/cli.txt"

echo ""
echo "=== 5. Job-scoped Tunnel, Token Rotate, Alias & Cleanup ==="
TUN_JSON=$("$RVISOR" --json tunnel "$CLONE_ID" 8080)
TUN_ID=$(printf '%s' "$TUN_JSON" | json_str tunnel_id)
TUN_GEN=$(printf '%s' "$TUN_JSON" | json_str generation)
echo "Opened tunnel: $TUN_ID (gen=$TUN_GEN)"
"$RVISOR" tunnels "$CLONE_ID"
"$RVISOR" tunnel-rotate "$CLONE_ID" 8080
"$RVISOR" untunnel "$CLONE_ID" 8080

"$RVISOR" alias set "$ALIAS_NAME" "$CLONE_ID"
"$RVISOR" alias get "$ALIAS_NAME"
"$RVISOR" alias delete "$ALIAS_NAME"

echo ""
echo "=== 6. Function pool, Cron trigger, Workflow & Frontend views ==="
FN_SPEC="${RVISOR_SHELL_SPEC_DIGEST:-${RVISOR_SPEC_DIGEST:-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa}}"
"$RVISOR" function create "$FN_NAME" --queue-object-id 900123 --spec-digest "$FN_SPEC" --min-replicas 0 --max-replicas 2
"$RVISOR" function ls
"$RVISOR" cron create "$CRON_NAME" --expr "*/30 * * * *" --target-function "$FN_NAME"
"$RVISOR" cron ls
"$RVISOR" workflow create "$WF_NAME" --entry-function "$FN_NAME" --step ingest --step score
"$RVISOR" workflow ls

"$RVISOR" frontend sandboxes | head -n 15
"$RVISOR" frontend workers | head -n 15
"$RVISOR" quotas

echo ""
echo "=== 7. List & Terminate (trap cleans up all remaining resources) ==="
"$RVISOR" ls
echo "PASS: pure-CLI end-to-end walkthrough completed cleanly."
