# arm64 Linux development and test container for rvisor.
#
# Used automatically by `cargo xtask linux-test <crate>` on macOS hosts.
# See docker/README.md for documented run flags and kernel capability notes.
FROM rust:1.100.0-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        binutils \
        ca-certificates \
        curl \
        e2fsprogs \
        file \
        musl-tools \
        procps \
        strace \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy \
    && rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl

WORKDIR /work
