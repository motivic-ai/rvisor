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

/// Monotonic binary version tag for `rvisor-conformance` (single source of truth from `rvisor-protocol`).
pub const BINARY_VERSION_TAG: &str = rvisor_protocol::BINARY_VERSION_TAG;

/// Canonical `-V` / `--version` line printed by `rvisor-conformance`.
pub fn version_string() -> String {
    format!("rvisor-conformance {BINARY_VERSION_TAG}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix::{ComparisonMatrix, HostMetadata, PassMatrix, RunnerColumn};

    #[test]
    fn version_string_and_cli_flags_match_protocol_tag() {
        assert_eq!(BINARY_VERSION_TAG, rvisor_protocol::BINARY_VERSION_TAG);
        assert_eq!(
            version_string(),
            format!("rvisor-conformance {}", rvisor_protocol::BINARY_VERSION_TAG)
        );
        cli::run_cli(&["-V".to_owned()]).expect("-V should succeed");
        cli::run_cli(&["--version".to_owned()]).expect("--version should succeed");
    }

    #[test]
    fn pass_matrix_and_comparison_matrix_emit_binary_version_and_parse_legacy_json() {
        let host = HostMetadata::detect("native");
        let pass = PassMatrix::new(host, 42, vec![]);
        assert_eq!(pass.binary_version, BINARY_VERSION_TAG);

        let pass_json = pass.to_json().to_json_compact();
        assert!(
            pass_json.contains(&format!("\"binary_version\":\"{BINARY_VERSION_TAG}\"")),
            "pass_json: {pass_json}"
        );
        let pass_md = pass.to_markdown();
        assert!(
            pass_md.contains(&format!("**Binary version:** `{BINARY_VERSION_TAG}`")),
            "pass_md: {pass_md}"
        );
        let parsed_pass = PassMatrix::from_json_str(&pass_json).expect("roundtrip PassMatrix");
        assert_eq!(parsed_pass.binary_version, BINARY_VERSION_TAG);

        // Legacy PassMatrix JSON without `binary_version` must still parse cleanly.
        let legacy_pass_json = r#"{"schema_version":1,"wall_elapsed_ms":10,"results":[]}"#;
        let legacy_pass =
            PassMatrix::from_json_str(legacy_pass_json).expect("legacy PassMatrix should parse");
        assert!(legacy_pass.binary_version.is_empty());

        let cmp = ComparisonMatrix::new(
            RunnerColumn::Measured(Box::new(pass)),
            RunnerColumn::unavailable("skipped"),
            RunnerColumn::unavailable("skipped"),
        );
        assert_eq!(cmp.binary_version, BINARY_VERSION_TAG);
        let cmp_json = cmp.to_json().to_json_compact();
        assert!(
            cmp_json.contains(&format!("\"binary_version\":\"{BINARY_VERSION_TAG}\"")),
            "cmp_json: {cmp_json}"
        );
        let cmp_summary = cmp.format_text_summary();
        assert!(
            cmp_summary.contains(&format!("[binary_version={BINARY_VERSION_TAG}]")),
            "cmp_summary: {cmp_summary}"
        );
        let cmp_md = cmp.to_markdown();
        assert!(
            cmp_md.contains(&format!("**Binary version:** `{BINARY_VERSION_TAG}`")),
            "cmp_md: {cmp_md}"
        );
        let parsed_cmp =
            ComparisonMatrix::from_json_str(&cmp_json).expect("roundtrip ComparisonMatrix");
        assert_eq!(parsed_cmp.binary_version, BINARY_VERSION_TAG);

        // Legacy ComparisonMatrix JSON without `binary_version` must still parse cleanly.
        let legacy_cmp_json = r#"{"schema_version":1,"runners":{"native":{"available":false,"reason":"n/a"},"runsc":{"available":false,"reason":"n/a"},"rvisor":{"available":false,"reason":"n/a"}}}"#;
        let legacy_cmp = ComparisonMatrix::from_json_str(legacy_cmp_json)
            .expect("legacy ComparisonMatrix should parse");
        assert!(legacy_cmp.binary_version.is_empty());
    }
}
