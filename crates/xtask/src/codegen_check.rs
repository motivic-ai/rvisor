//! Zero-drift codegen verification for `cargo xtask check`.
//!
//! Invokes `rvrpc-codegen --check` against `schema/rvisor_edge.toml` and
//! `schema/rvisor_http.toml` without requiring network access or npm.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::util::run_checked;

pub(crate) fn verify_codegen_freshness(root: &Path) -> Result<(), String> {
    run_checked(
        Command::new("cargo").current_dir(root).args([
            "run",
            "--quiet",
            "-p",
            "rvisor-rpc",
            "--bin",
            "rvrpc-codegen",
            "--",
            "--check",
            "--schema",
            "crates/rvisor-rpc/schema/rvisor_edge.toml",
            "--rust-out",
            "crates/rvisor-rpc/src/edge.rs",
            "--python-out",
            "crates/rvisor-rpc/python/rvisor_edge_rvrpc.py",
            "--http-schema",
            "crates/rvisor-rpc/schema/rvisor_http.toml",
            "--http-rust-out",
            "crates/rvisor-sdk/src/generated.rs",
            "--http-python-out",
            "python/src/rvisor/_generated.py",
            "--ts-out",
            "sdk/ts/src/generated.ts",
            "--openapi-out",
            "docs/openapi.json",
        ]),
        "rvrpc-codegen --check",
    )?;

    let rpc_py = root.join("crates/rvisor-rpc/python/rvisor_edge_rvrpc.py");
    let sdk_py = root.join("python/src/rvisor/rvisor_edge_rvrpc.py");
    let rpc_raw = fs::read_to_string(&rpc_py)
        .map_err(|e| format!("failed to read {}: {e}", rpc_py.display()))?;
    let sdk_raw = fs::read_to_string(&sdk_py)
        .map_err(|e| format!("failed to read {}: {e}", sdk_py.display()))?;
    if rpc_raw != sdk_raw {
        return Err(format!(
            "{} is out of sync with {} — copy the generated file to keep them identical",
            sdk_py.display(),
            rpc_py.display()
        ));
    }

    Ok(())
}
