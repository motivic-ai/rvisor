# rvisor arm64 Linux Dev Container

This directory defines the arm64 Linux container used by `cargo xtask linux-test <crate>` when developing on macOS arm64.

## Image Build

```sh
docker build --platform linux/arm64 -t rvisor-dev:arm64 -f docker/dev.Dockerfile .
```

`cargo xtask linux-test` builds this image automatically if `rvisor-dev:arm64` does not exist locally (pass `--rebuild` to force a rebuild).

## Run Flags

Default G1 run flags used by `cargo xtask linux-test <crate>`:

```sh
docker run --rm \
  --platform linux/arm64 \
  -v "<repo-root>:/work" \
  -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test -p <crate> -- --include-ignored
```

Why these flags:

- **No `--privileged` or extra capabilities are needed for G1.** Docker's default seccomp profile on Linux >= 4.8 allows `ptrace` (`PTRACE_TRACEME`, `PTRACE_SYSEMU`, `PTRACE_GETREGSET` for `NT_PRSTATUS`, `NT_PRFPREG`, and `NT_ARM_TLS`, `PTRACE_SEIZE`) and `process_vm_readv`.
- **Optional `--unconfined`:** Pass `--unconfined` to `cargo xtask linux-test` when testing features blocked by Docker's default seccomp profile (`unshare`, `personality(ADDR_NO_RANDOMIZE)`, or seccomp jails). This adds `--security-opt seccomp=unconfined`.
- **Isolated target directory:** `CARGO_TARGET_DIR=/work/target/linux-arm64` keeps Linux artifacts separate from macOS host artifacts and separate per git worktree.
- **No fixed names, ports, or host `/tmp` mounts:** Each invocation runs a fresh `--rm` container with isolated `/tmp`, PID, and network namespaces so parallel agents on one machine do not collide.

## Fixture Downloads

`cargo xtask fixtures` downloads its pinned inputs with `curl` (in the image) and checks each one's SHA-256 before use. Without network in the container, seed the cache from the host: put the files at the paths below under the repository's `target/fixtures/`, with the names and digests pinned in `crates/xtask/src/main.rs`; a file whose digest matches is used and nothing is downloaded.

- `downloads/<arch>-busybox-static-1.37.0-r15.apk` (`<arch>` is `aarch64` or `x86_64`)
- `<arch>-linux-gnu/ubuntu-base.tar.gz` for `fixtures --ubuntu`

## Known Dev-VM Limits on macOS

- Default Docker Desktop Linux VM RAM on macOS is ~7.7 GiB. If parallel builds exhaust VM memory and a compiler is OOM-killed (`SIGKILL` / exit 137), `cargo xtask` reports that plainly.
- Docker Desktop's LinuxKit kernel has no `/dev/kvm`, no `CONFIG_USERFAULTFD`, and arm64 Linux has no soft-dirty tracking. KVM backends, userfaultfd write-protect dirty tracking, and 64-thread scaling benchmarks must be run on bare-metal/VM Linux hardware.
