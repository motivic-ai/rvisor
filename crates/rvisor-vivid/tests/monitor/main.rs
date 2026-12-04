//! Black-box integration tests for the `rvisor-vivid-monitor` binary on x86-64 and arm64 Linux.

#![forbid(unsafe_code)]

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod helpers;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod lifecycle;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod controls;

// CI reruns fully qualified names beginning with linux_ with capture disabled and checks for skips.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[path = "agent.rs"]
mod linux_agent;
