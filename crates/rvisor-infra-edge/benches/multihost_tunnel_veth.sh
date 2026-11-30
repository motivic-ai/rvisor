#!/usr/bin/env bash
# multihost_tunnel with the switch and edge roles in two network namespaces joined by a veth
# pair (MTU 9001, GRO on both ends), unprivileged (unshare -Urn). Variants run interleaved:
# round 1 runs each variant once, then round 2, and so on.
#
#   bash crates/rvisor-infra-edge/benches/multihost_tunnel_veth.sh
#
# VARIANTS  space-separated, each `base` or `+`-joined settings, default "base gso gso+gro
#           gso+gro+egso": gso = RVISOR_NET_TUNNEL_GSO=1 (switch), gro =
#           RVISOR_EDGE_TUNNEL_RX_GRO=1, egso = RVISOR_EDGE_INTERNET_TX_GSO=1
# ROUNDS    default 3
# MT_BIN    run this multihost_tunnel binary instead of building one
# RVISOR_NET_* and RVISOR_EDGE_* settings are passed through to both roles.
set -euo pipefail
cd "$(dirname "$0")/../../.."

bin=${MT_BIN:-}
if [ -z "$bin" ]; then
    bin=$(cargo bench -q -p rvisor-infra-edge --bench multihost_tunnel --no-run --message-format=json 2>/dev/null |
        grep -o '"executable":"[^"]*multihost_tunnel[^"]*"' | tail -1 | cut -d'"' -f4)
fi
[ -x "$bin" ] || { echo "multihost_tunnel binary not found" >&2; exit 1; }

export MT_BIN_PATH=$bin VARIANTS=${VARIANTS:-base gso gso+gro gso+gro+egso} ROUNDS=${ROUNDS:-3}
# Each namespace mounts its own sysfs so the bench reads its own interfaces' MTU; everything
# runs in one PID namespace, so nothing outlives it.
exec timeout -s KILL "${MT_TIMEOUT:-7200}" unshare -Urnm --pid --mount-proc --fork --kill-child bash -c '
set -euo pipefail
mount -t sysfs sysfs /sys
ip link set lo up
unshare -nm --fork --kill-child sh -c "mount -t sysfs sysfs /sys; exec sleep infinity" \
    </dev/null >/dev/null 2>&1 &
holder=$!
trap "kill -KILL $holder 2>/dev/null || true" EXIT
sleep 0.5
holder=$(cat /proc/$holder/task/*/children | tr -d " ")
ip link add veth0 mtu 9001 type veth peer name veth1 mtu 9001 netns "$holder"
ip addr add 10.201.0.1/24 dev veth0
ip link set veth0 up
ethtool -K veth0 gro on >/dev/null
nsenter -t "$holder" -n -m sh -c "ip link set lo up; ip addr add 10.201.0.2/24 dev veth1; ip link set veth1 up; ethtool -K veth1 gro on >/dev/null"
for _ in $(seq 50); do
    [ "$(cat /sys/class/net/veth0/operstate)" = up ] &&
        [ "$(nsenter -t "$holder" -n -m cat /sys/class/net/veth1/operstate)" = up ] && break
    sleep 0.1
done
echo "### $(uname -r), $(nproc) cpus, load $(cut -d" " -f1-3 /proc/loadavg)"
for round in $(seq 1 "$ROUNDS"); do
    for v in $VARIANTS; do
        gso=0; gro=0; egso=0
        for f in ${v//+/ }; do
            case "$f" in gso) gso=1;; gro) gro=1;; egso) egso=1;; base) ;; *) echo "bad variant $v" >&2; exit 1;; esac
        done
        echo "### variant=$v round=$round load $(cut -d" " -f1-3 /proc/loadavg)"
        nsenter -t "$holder" -n -m env RVISOR_NET_ROLE=switch RVISOR_LISTEN=10.201.0.2:7000 \
            timeout 900 "$MT_BIN_PATH" --bench >/dev/null &
        sw=$!
        RVISOR_NET_ROLE=edge RVISOR_NET_PEER_ADDR=10.201.0.2:7000 RVISOR_NET_TUNNEL_GSO=$gso \
            RVISOR_EDGE_TUNNEL_RX_GRO=$gro RVISOR_EDGE_INTERNET_TX_GSO=$egso timeout 900 "$MT_BIN_PATH" --bench || echo "### edge exit $?"
        wait "$sw" || echo "### switch exit $?"
    done
done
echo "### done, load $(cut -d" " -f1-3 /proc/loadavg)"
'
