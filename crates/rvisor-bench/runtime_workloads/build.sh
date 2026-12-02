#!/usr/bin/env bash
# Build identical optimized Linux x86-64 binaries for every runtime.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
mkdir -p "${1:?usage: build.sh OUTPUT_DIRECTORY}"
out=$(cd "$1" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
curl -fsSL https://www.7-zip.org/a/7z2301-linux-x64.tar.xz -o 7z.tar.xz
curl -fsSL https://codeload.github.com/axboe/fio/tar.gz/refs/tags/fio-3.39 -o fio.tar.gz
curl -fsSL https://www.cs.virginia.edu/stream/FTP/Code/stream.c -o stream.c
sha256sum --check <<'SUMS'
23babcab045b78016e443f862363e4ab63c77d75bc715c0b3463f6134cbcf318  7z.tar.xz
e2f4ff137061b44ceb83a55eb9ca8856fe188db6d9b00cb59f8629c9162afe0a  fio.tar.gz
a52bae5e175bea3f7832112af9c085adab47117f7d2ce219165379849231692b  stream.c
SUMS
tar -xJf 7z.tar.xz 7zzs
install -m 755 7zzs "$out/7zzs"
gcc -O3 -static -std=c11 -D_DEFAULT_SOURCE -march=x86-64 -DSTREAM_ARRAY_SIZE=33554432 -DNTIMES=12 stream.c -lm -o "$out/stream"
gcc -O3 -static -std=c11 -Wall -Wextra -Werror -march=x86-64 "$src/io-check.c" -o "$out/io-check"
strip "$out/stream" "$out/io-check"
tar -xzf fio.tar.gz
cd fio-fio-3.39
./configure --build-static --disable-native --disable-numa --disable-rdma --disable-rados --disable-rbd --disable-http --disable-shm --disable-lex --disable-pmem --disable-xnvme --disable-isal --disable-libblkio
make -j"${JOBS:-4}" fio
strip -o "$out/fio-stock" fio
# Select fio's upstream select(2) helper-timer path on every backend. The
# Linux compile-time timerfd probe reflects the build host, not the guest.
sed -i '/^#define CONFIG_HAVE_TIMERFD_CREATE$/d' config-host.h
make -j"${JOBS:-4}" fio
strip -o "$out/fio" fio
(cd "$out" && sha256sum 7zzs fio fio-stock stream io-check)
