#!/usr/bin/env bash
# Runs this crate's arm64 tests against KVM from an x86-64 Linux host: cross-builds them for
# aarch64 musl, boots an arm64 Linux guest under QEMU TCG with emulated EL2 and a GICv3, and runs
# them in that guest. For correctness only: nothing timed here is a benchmark number.
#
#   bash crates/rvisor-kernel-platform/tests/arm64_el2.sh [cargo test selectors]
#
# The selectors default to `--test kvm_machine_arm64`. Needs curl, cpio, python3, and either
# qemu-system-aarch64 on PATH or docker (EL2_QEMU_IMAGE names an Alpine image to install it in).
# Optional `EL2_PACKAGE` selects the workspace crate whose tests are built (default:
# `rvisor-kernel-platform`; must match `^[a-z][a-z0-9-]*$`). A crate whose tests depend on `ring`
# (`rvisor-vivid`) needs a C compiler for the target in the environment:
# `CC_aarch64_unknown_linux_musl=clang AR_aarch64_unknown_linux_musl=llvm-ar`.
# Optional `EL2_FILES` names a host directory whose regular files directly inside it, other than
# dotfiles, are copied into the guest at `/files` (a relative path is taken from the repository
# root; a symlink to a regular file is copied as that file).
# Optional `EL2_GUEST_ENV` holds space-separated `NAME=value` pairs exported by `/init` before
# running the tests (each pair must match `^[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_.,:/-]*$`).
# Optional `EL2_MEM_MIB` is the guest's memory in MiB (default 1024).
# Optional `EL2_DENY` is a fixed string on one line; the run fails if a line of the guest's output
# contains it (`EL2_DENY='skipping '` makes a test that skipped a failure).
# Optional `EL2_REQUIRE` holds space-separated test names on one line (each must match
# `^[A-Za-z0-9_:]+$`); the run fails unless each is a test of one of the binaries that the binary
# does not ignore (a binary runs every such test).
# The guest's userland is BusyBox at `/bin/busybox`, with `sh`, `sleep` and `mkfifo` linked to it.
#
# Exits 0 only if the guest had /dev/kvm and every test binary passed, and non-zero otherwise.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

target=aarch64-unknown-linux-musl
# Debian's arm64 kernel has KVM and userfaultfd built in; Alpine's `virt` kernel has no userfaultfd.
kernel_url=https://snapshot.debian.org/archive/debian/20261201T000000Z/dists/trixie/main/installer-arm64/20250803+deb13u8/images/netboot/debian-installer/arm64/linux
kernel_sha256=0c57da85c644612106cba32d3528151c73b752ad72eb0f20b898f677406e5e65
kernel=$PWD/target/el2/linux-debian-13
busybox=target/fixtures/aarch64-linux-musl/busybox
[ $# -gt 0 ] || set -- --test kvm_machine_arm64

package=${EL2_PACKAGE:-rvisor-kernel-platform}
if [[ ! "$package" =~ ^[a-z][a-z0-9-]*$ ]]; then
    echo "invalid EL2_PACKAGE: $package" >&2
    exit 1
fi

if [ -n "${EL2_FILES:-}" ] && [ ! -d "$EL2_FILES" ]; then
    echo "invalid EL2_FILES: $EL2_FILES" >&2
    exit 1
fi

guest_env_exports=""
if [ -n "${EL2_GUEST_ENV:-}" ]; then
    if [[ "$EL2_GUEST_ENV" == *$'\n'* ]]; then
        echo "invalid EL2_GUEST_ENV: newline" >&2
        exit 1
    fi
    read -r -a guest_env_pairs <<< "$EL2_GUEST_ENV"
    for pair in ${guest_env_pairs[@]+"${guest_env_pairs[@]}"}; do
        if [[ ! "$pair" =~ ^[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_.,:/-]*$ ]]; then
            echo "invalid EL2_GUEST_ENV entry: $pair" >&2
            exit 1
        fi
        guest_env_exports+="export $pair"$'\n'
    done
fi

if [[ "${EL2_DENY:-}" == *$'\n'* ]]; then
    echo "invalid EL2_DENY: newline" >&2
    exit 1
fi

mem_mib=${EL2_MEM_MIB:-1024}
if [[ ! "$mem_mib" =~ ^[1-9][0-9]*$ ]]; then
    echo "invalid EL2_MEM_MIB: $mem_mib" >&2
    exit 1
fi

if [[ "${EL2_REQUIRE:-}" == *$'\n'* ]]; then
    echo "invalid EL2_REQUIRE: newline" >&2
    exit 1
fi
read -r -a required <<< "${EL2_REQUIRE:-}"
for name in ${required[@]+"${required[@]}"}; do
    if [[ ! "$name" =~ ^[A-Za-z0-9_:]+$ ]]; then
        echo "invalid EL2_REQUIRE entry: $name" >&2
        exit 1
    fi
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if ! echo "$kernel_sha256  $kernel" | sha256sum --check --status 2>/dev/null; then
    curl -fsSL --retry 3 -o "$work/kernel" "$kernel_url"
    echo "$kernel_sha256  $work/kernel" | sha256sum --check --quiet
    mkdir -p "$(dirname "$kernel")"
    mv -f "$work/kernel" "$kernel"
fi
[ -x "$busybox" ] || cargo xtask fixtures --arch arm64

root=$work/root
mkdir -p "$root"/{bin,dev,proc,sys,tmp,tests,el2}
for name in ${required[@]+"${required[@]}"}; do
    echo "$name"
done > "$root/el2/required"
: > "$root/el2/runs"
# The guest's verdict carries this, so that no line a test prints can be taken for it.
token=$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
echo "$token" > "$root/el2/token"
cp "$busybox" "$root/bin/busybox"
for applet in sh sleep mkfifo; do
    ln -s busybox "$root/bin/$applet"
done
cargo test -p "$package" --target "$target" --no-run --message-format=json "$@" |
    python3 -c '
import json, shutil, sys
for line in sys.stdin:
    message = json.loads(line) if line.startswith("{") else {}
    exe = message.get("executable")
    if exe and message.get("profile", {}).get("test"):
        shutil.copy(exe, sys.argv[1])
' "$root/tests"
# After the build, so that a file in `EL2_FILES` that the build makes is the one just built.
if [ -n "${EL2_FILES:-}" ]; then
    mkdir -p "$root/files"
    for f in "$EL2_FILES"/*; do
        [ -f "$f" ] || continue
        cp -- "$f" "$root/files/"
    done
fi
{
    cat <<'EOF'
#!/bin/busybox sh
/bin/busybox mount -t devtmpfs dev /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sys /sys
/bin/busybox mount -t tmpfs tmp /tmp
/bin/busybox uname -srm
/bin/busybox grep MemTotal /proc/meminfo
EOF
    printf '%s' "$guest_env_exports"
    cat <<'EOF'
rc=0
[ -c /dev/kvm ] || { echo "no /dev/kvm in the guest"; rc=1; }
for t in /tests/*; do
    "$t" --list --format terse > /el2/all || rc=1
    "$t" --list --ignored --format terse > /el2/ignored || rc=1
    while IFS= read -r name; do
        /bin/busybox grep -q -x -F -- "$name: test" /el2/all &&
            ! /bin/busybox grep -q -x -F -- "$name: test" /el2/ignored && echo "$name" >> /el2/runs
    done < /el2/required
    "$t" --test-threads=1 --nocapture || rc=1
done
while IFS= read -r name; do
    /bin/busybox grep -q -x -F -- "$name" /el2/runs ||
        { echo "arm64_el2: required test did not run: $name"; rc=1; }
done < /el2/required
IFS= read -r token < /el2/token
echo "el2-exit=$rc $token"
/bin/busybox poweroff -f
EOF
} > "$root/init"
chmod +x "$root/init"
(cd "$root" && find . | cpio -o -H newc --quiet | gzip -1) > "$work/initramfs.gz"

qemu=(qemu-system-aarch64)
if command -v qemu-system-aarch64 > /dev/null; then
    qemu-system-aarch64 --version | sed -n 1p
else
    qemu=(docker run --rm -i -v "$work:$work:ro" -v "$kernel:$kernel:ro" "${EL2_QEMU_IMAGE:-alpine:3.21}"
        sh -c 'apk add -q qemu-system-aarch64 > /dev/null && qemu-system-aarch64 --version | sed -n 1p >&2 &&
            exec qemu-system-aarch64 "$@"' qemu)
fi
timeout "${EL2_TIMEOUT:-900}" "${qemu[@]}" \
    -machine virt,virtualization=on,gic-version=3 -cpu max -smp 2 -m "$mem_mib" \
    -nographic -no-reboot -nic none -kernel "$kernel" -initrd "$work/initramfs.gz" \
    -append "console=ttyAMA0 quiet panic=-1 hugepagesz=2M hugepages=8" < /dev/null | tee "$work/console.log"
LC_ALL=C sed $'s/\r$//' "$work/console.log" > "$work/console.txt"
rc=0
if [ -n "${EL2_DENY:-}" ] && grep -n -F -- "$EL2_DENY" "$work/console.txt" >&2; then
    echo "arm64_el2: the guest's output contains '$EL2_DENY'" >&2
    rc=1
fi
grep -q -x -F -- "el2-exit=0 $token" "$work/console.txt" || rc=1
exit "$rc"
