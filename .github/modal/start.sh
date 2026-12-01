# Invoked by bash as root in a fresh Ubuntu VM. GitHub runner labels are selectors.
set -euo pipefail
chgrp runner /dev/net/tun
chmod g+rw /dev/net/tun
# The kernel sized this for the memory the VM booted with; the VM is given more as it works.
sysctl -q -w net.ipv4.tcp_mem='92568 123424 185136'
install -d -m 0755 /run/rvisor-ci
cd /home/runner/actions
mv bin/Runner.Worker bin/Runner.Worker.real
cat > bin/Runner.Worker <<'GATE'
#!/bin/sh
# Wait before starting the executable that receives and evaluates workflow steps.
# A cancelled or rejected assignment never executes Runner.Worker.real.
for i in $(seq 1 120); do
    if [ -f /run/rvisor-ci/assigned ]; then
        exec "$(dirname "$0")/Runner.Worker.real" "$@"
    fi
    sleep 1
done
exit 1
GATE
chmod 0755 bin/Runner.Worker
IFS= read -r -t 120 jit
# Reap orphaned test descendants inside this job, as init does on conventional runners.
# The listener gives its worker this many seconds to take the job (30 unless set; it accepts 30 to 300),
# then drops the job without a word to GitHub. It has to outlast the gate above.
exec /usr/bin/tini -s -- sudo -Hu runner env PATH="/home/runner/.cargo/bin:$PATH" \
    GITHUB_ACTIONS_RUNNER_CHANNEL_TIMEOUT=150 \
    bash -c 'umask 022; exec ./bin/Runner.Listener run --jitconfig "$1"' bash "$jit"
