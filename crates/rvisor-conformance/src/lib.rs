#![forbid(unsafe_code)]

//! gVisor Linux syscall conformance harness and end-to-end integration runner
//! (Package W4 / Gate G1 I1).
//!
//! Modules:
//! - [`build_parser`]: Starlark/Bazel parser for `test/syscalls/linux/BUILD` and `test/syscalls/BUILD`.
//! - [`catalog`]: Automatic target classification into progressive tiers (`g1-adjacent`,
//!   `single-thread`, `threaded`), curated presets (`tier0`/`g1-adjacent`,
//!   `tier1`/`vfs-proc`, `tier2`/`threads-readiness-pty`, `tier3`/`net-sockets`), and category tags.
//! - [`elf`]: Pure-Rust ELF header/program-header inspector verifying zero `PT_INTERP`.
//! - [`builder`]: Reproducible fully-static C++ builder (`abseil-cpp` + `googletest` + gVisor tests).
//! - [`gtest`]: per-case results from GoogleTest stdout and `--gtest_list_tests`.
//! - [`runner`]: Parallel isolated runner (`native`, `rvisor` direct & control-socket, `runsc`) with RAII process-tree reaping.
//! - [`matrix`]: Single-runner and 3-column (`native` | `runsc` | `rvisor`) JSON & Markdown pass matrices plus baseline regression diffing.
//! - [`triage`]: Kernel work queue: native `strace` census of syscalls missing from `rvisor-kernel-sys`.
//! - [`json`]: Minimal zero-dependency RFC 8259 JSON parser and serializer.
//! - [`cli`]: CLI driver invoked by `rvisor-conformance` and `cargo xtask conform`.

pub mod build_parser;
pub mod builder;
pub mod catalog;
pub mod cli;
pub mod elf;
pub mod gtest;
pub mod json;
pub mod matrix;
pub mod runner;
pub mod triage;
