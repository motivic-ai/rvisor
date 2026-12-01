# `rvisor-warden` — Package R8

## Goal

Implement the per-sandbox `rvisor-warden` binary for Gate G1:

- Bind the listening Unix control socket (`--control-socket <path>`) before booting the guest — the warden **never** connects out; the worker connects to it.
- Speak `rvisor_protocol::WardenControlMessage` over the control socket (`StartColdBoot`, `Ready`, `Terminate`, `QueryStatus`, `Status`, `Exited`, `Error`).
- Load the cold-boot `Spec` index blob and image ELF blob from `--blob-dir <dir>` using `rvisor-blob` (`B0`).
- Initialize the process-wide Linux `Host` (`init_host`) and arm64 `ptrace` `Platform` (`R3`), boot the static arm64 ELF binary (`R4`–`R7d`), and reply `WardenControlMessage::Ready` once the sandbox is live.
- On `Terminate { grace_ms }`, deliver `SIGTERM` to the guest; if the guest does not exit within `grace_ms`, force-terminate it.
- Atomically persist the final `ExitRecord` to `--exit-journal <path>` (surviving a worker process restart) and emit `WardenControlMessage::Exited` if a client is connected.
- Tear down all stub processes, extents, and temporary resources cleanly on exit.

Keep the crate `#![forbid(unsafe_code)]`.

## CLI Contract (Used by Black-Box Tests)

```sh
rvisor-warden --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path> [--export-root <file>]
```

### Root Export at Exit (`--export-root <file>`)

Accepted with direct `--image` mode and control-socket mode (`--job-dir` / `--control-socket`), rejected with `--run` / `--rootfs`:

- Any stale `<file>` is removed at warden startup before the guest runs.
- On a normal guest exit with status `0` from an `RVIM` image root, the warden exports the root overlay back into the same blob store (an untouched root exports the base image id) and atomically writes `<66-hex-BlobId>\n` to `<file>` (usable directly as `--image $(cat <file>)`).
- In control-socket mode, `<file>` is written before `--exit-journal` is atomically renamed into place and before `WardenControlMessage::Exited` is emitted, so any reader observing either sees the file already present.
- An absent `<file>` means no image was produced (non-zero exit, signal, or export failure). In direct `--image` mode, an export failure after exit `0` logs to stderr and exits non-zero.

## Needs Merged First

- `R3`, `R4`, `R5`, `R6`, `R7a`, `R7b`, `R7c`, `R7d`, `B0`.

## Acceptance Command

```sh
cargo xtask linux-test rvisor-warden acceptance_r8
```

`tests/acceptance_r8.rs` is a black-box test against the `rvisor-warden` binary using both the `spinloop` and `spinloop-raw-sigaction` fixtures. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Warden never connects out:** Binding the listening Unix socket before jailing/running lets the worker restart and re-attach cleanly.
- **Test BOTH fixtures:** The standard musl `spinloop` sets `SA_RESTORER` and masks a broken trampoline page; `spinloop-raw-sigaction` verifies the Rule H2 trampoline page end to end.
- **Atomic exit journal:** Write the `ExitRecord` via temp-file + rename so a restarting worker never reads a truncated journal file or loses an exit that happened while the worker was down.
- **No leaked stub processes or resources:** Ensure every exit path (normal exit, signal exit, control error, or `Terminate`) reaps stub processes and releases host memory regions cleanly.
