# rvisor

**rvisor** is a Rust sandbox runtime, microVM monitor, and regional compute platform for running untrusted workloads with fast cold start, live memory/GPU snapshotting, and strong multi-tenant isolation.

## Architecture

- **Sandbox runtime (`rvisor-warden`, `rvisor-kernel-*`):** A userspace Linux kernel in Rust per sandbox (x86-64 and arm64) with fixed guest address-space layout for portable snapshots, forks, and restores, plus GPU brokering (`rvisor-warden-gpu`, `rvisor-warden-gpuio`).
- **MicroVM runtime (`rvisor-vivid`, `rvisor-guest`):** A KVM virtual machine monitor running a guest Linux kernel with a minimal static guest agent (`rvisor-vivid-agent`) for full kernel workloads.
- **Per-machine worker (`rvisor-worker`, `rvisor-worker-pager`, `rvisor-worker-switch`, `rvisor-worker-data`):** Supervises `rvisor`, `vivid`, and operator `bare` jobs, serves demand-paged images/snapshots and shared volumes, and terminates virtual networking and data-plane grants.
- **Regional control plane (`rvisor-infra-*`):** Raft-replicated request log (`rvisor-infra-log`), cluster membership (`rvisor-infra-membership`), placement scheduler (`rvisor-infra-scheduler`), HTTP + RVRP API (`rvisor-infra-api`), autoscaler (`rvisor-infra-autoscaler`), L4/L7 edge router (`rvisor-infra-edge`), OCI/image registry (`rvisor-infra-registry`), volume service (`rvisor-infra-volume`), distributed data plane (`rvisor-infra-data`), SVID identity (`rvisor-infra-svid`), and AMI catalog (`rvisor-infra-ami`).
- **Clients, SDKs, and tooling (`rvisor`, `rvisor-sdk`, `rvisor-rpc`, `python/`, `dashboard/`, `e2e/`, `rvisor-bench`, `rvisor-conformance`, `crates/xtask`):** Unified CLI and local multi-worker stack launcher, Rust and zero-dependency Python SDKs, web dashboard, conformance suite, and 3-column (`native | runsc | rvisor`) benchmark scoreboards.

## Quick Start

rvisor targets **Linux** (`x86_64` and `arm64`) for workers, wardens, and Vivid, and **Linux or macOS** for the CLI and SDKs. The Rust toolchain is pinned in [`rust-toolchain.toml`](rust-toolchain.toml).

```bash
# Run workspace policy checks, rustfmt, cargo check, and clippy (-D warnings)
cargo xtask check

# Run default workspace unit and contract tests
cargo test --workspace

# Build musl guest fixtures (add --ubuntu for Ubuntu 24.04 rootfs, --vivid for Vivid kernel + rootfs)
cargo xtask fixtures --ubuntu

# Launch a local control plane + worker stack
cargo xtask local-stack

# Run the unified Python SDK end-to-end test suite (self-contained loopback mock)
cargo xtask e2e -- --self-test --tier all
```

For end-to-end runnable demo applications, fleet setup, and CLI usage, see [`examples/README.md`](examples/README.md). For end-to-end test tiers and GPU E2E verification, see [`e2e/README.md`](e2e/README.md).

## Repository Guide

- [`AGENTS.md`](AGENTS.md) — Architecture contracts, crate dependency rules, unsafe allowlist, build/test commands, and development workflow.
- [`docs/swaths/`](docs/swaths/) — Swath ownership and subsystem handbooks.
- [`docs/roadmap/`](docs/roadmap/) — Technical roadmaps by swath.
- [`crates/rvisor-bench/BENCHMARKS.md`](crates/rvisor-bench/BENCHMARKS.md) — Recorded runtime, snapshot, control-plane, and GPU benchmarks.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
