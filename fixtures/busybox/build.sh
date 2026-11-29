#!/usr/bin/env bash
# Build a static musl busybox from a pinned source release.
#
#   fixtures/busybox/build.sh <work-dir> <output-binary>
#
# Native builds only (host arch == guest arch). Needs curl, tar, bzip2, make,
# and musl-gcc (Debian/Ubuntu: `apt-get install musl-tools`).
set -euo pipefail

VERSION=1.36.1
SHA256=b8cc24c9574d809e7279c3be349795c5d5ceb6fdf19ca709f80cde50e47de314
URL="https://busybox.net/downloads/busybox-${VERSION}.tar.bz2"

mkdir -p "$1"
work=$(cd "$1" && pwd)
mkdir -p "$(dirname "$2")"
out=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")

cd "$work"

tarball="busybox-${VERSION}.tar.bz2"
if ! echo "${SHA256}  ${tarball}" | sha256sum -c --status 2>/dev/null; then
    curl -sSfL --retry 3 --max-time 300 -o "${tarball}.part" "$URL"
    mv "${tarball}.part" "$tarball"
    echo "${SHA256}  ${tarball}" | sha256sum -c --status
fi

src="busybox-${VERSION}"
rm -rf "$src"
tar xjf "$tarball"

# musl-gcc hides /usr/include; expose only the kernel UAPI headers busybox needs.
multiarch=$(gcc -print-multiarch 2>/dev/null || echo "$(uname -m)-linux-gnu")
kh="$work/kernel-headers"
rm -rf "$kh"
mkdir -p "$kh"
for d in linux asm-generic mtd; do
    ln -s "/usr/include/$d" "$kh/$d"
done
ln -s "/usr/include/$multiarch/asm" "$kh/asm"

cd "$src"
make defconfig >/dev/null
sed -i 's/^# CONFIG_STATIC is not set/CONFIG_STATIC=y/' .config
# `tc` uses CBQ definitions dropped from Linux >= 6.8 UAPI headers.
sed -i 's/^CONFIG_TC=y/# CONFIG_TC is not set/' .config
make oldconfig </dev/null >/dev/null
make -j"$(nproc)" CC=musl-gcc CFLAGS="-isystem $kh" busybox >build.log 2>&1 || {
    tail -40 build.log >&2
    exit 1
}
cp busybox "$out.tmp.$$"
mv "$out.tmp.$$" "$out"
echo "built $out (busybox $VERSION, static musl)"
