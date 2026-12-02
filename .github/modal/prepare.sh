#!/usr/bin/env bash
# Run as root in a fresh Ubuntu 24.04 Modal VM, before registering with GitHub.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
arch=$(uname -m)
case "$arch" in
  x86_64)
    actions_arch=x64
    runner_sha=baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40
    nextest_sha=d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a ;;
  aarch64)
    actions_arch=arm64
    runner_sha=670adb2f268fe21dcbb58b3db0e0aa9d5b3bddfe2c651481336e561ff86de945
    nextest_sha=ca1f81a5b86533eb45ab97e0064aa88e925e53aab9a698ca6331a7cad1f85f07 ;;
  *) echo "Unsupported architecture $arch" >&2; exit 1 ;;
esac
apt-get -o Acquire::Retries=3 update
apt-get -o Acquire::Retries=3 install -y --no-install-recommends \
  build-essential ca-certificates curl file git clang lld cmake pkg-config libssl-dev \
  libicu74 libkrb5-3 musl-tools python3 sudo jq unzip zip zstd xz-utils rsync strace \
  iproute2 iputils-ping openssl procps time tini
rm -rf /var/lib/apt/lists/*
useradd --create-home --shell /bin/bash runner
echo 'runner ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/runner
chmod 0440 /etc/sudoers.d/runner
install -d -o runner -g runner /home/runner/actions
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
runner_version=2.338.2
nextest_version=0.9.152
download() {
  curl --fail --silent --show-error --location --retry 3 -o "$2" "$1"
  echo "$3  $2" | sha256sum --check --status
}
download "https://github.com/actions/runner/releases/download/v$runner_version/actions-runner-linux-$actions_arch-$runner_version.tar.gz" "$tmp/runner.tgz" "$runner_sha"
tar -xzf "$tmp/runner.tgz" -C /home/runner/actions
chown -R runner:runner /home/runner/actions
download "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$nextest_version/cargo-nextest-$nextest_version-$arch-unknown-linux-gnu.tar.gz" "$tmp/nextest.tgz" "$nextest_sha"
tar -xzf "$tmp/nextest.tgz" -C /usr/local/bin cargo-nextest
# The workflow selects its checked-in toolchain, including on toolchain bumps.
curl -fsSL --retry 3 https://sh.rustup.rs -o "$tmp/rustup.sh"
sudo -Hu runner sh -s -- -y --profile minimal --default-toolchain "$1" < "$tmp/rustup.sh"
sudo -Hu runner /home/runner/.cargo/bin/rustup component add rustfmt clippy
sudo -Hu runner /home/runner/.cargo/bin/rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
sudo -Hu runner /home/runner/actions/bin/Runner.Listener --version
/usr/local/bin/cargo-nextest nextest --version
