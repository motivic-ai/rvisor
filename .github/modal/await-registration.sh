# PID 1's child in a seed VM. Only a restored fork receives a JIT registration.
set -eu
umask 077
dir=/run/rvisor-ci-boot
mkdir "$dir"
while [ ! -f "$dir/armed" ]; do sleep 0.2; done
# Count awake intervals so time spent in snapshot storage does not consume the deadline.
for _ in $(seq 1 150); do
    if [ -f "$dir/ready" ]; then
        exec 3<"$dir/ready"
        rm "$dir/ready"
        exec bash "$dir/start" <&3 3<&-
    fi
    sleep 1
done
exit 1
