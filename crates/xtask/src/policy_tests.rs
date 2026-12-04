//! Unit tests for repository policy checks (`policy.rs`).

use std::env;
use std::fs;
use std::path::Path;

use crate::gpu_checkpoint;
use crate::policy::{
    check_binary_version_tag_match, check_kernel_dag_toml, check_toolchain_arg_dockerfile_match,
    check_toolchain_dockerfile_match, check_workspace_deps_toml, collect_crate_roots,
    depends_on_crate, has_forbid_unsafe_attr, verify_binary_version_alignment,
    verify_toolchain_alignment,
};
use crate::workspace_root;

#[test]
fn repo_policy_helpers_work() {
    assert!(has_forbid_unsafe_attr(
        "#![forbid(unsafe_code)]\n\nfn main() {}"
    ));
    assert!(!has_forbid_unsafe_attr("fn main() {}"));
    let toml = "[dependencies]\nrvisor-kernel-core = { workspace = true }\nrvisor-kernel-platform = { workspace = true }\n";
    assert!(depends_on_crate(toml, "rvisor-kernel-platform"));
    assert!(!depends_on_crate(toml, "rvisor-kernel-table"));
    assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, toml).is_err());

    // Strict kernel DAG: table (index 3) may depend on core (index 2) but not mm (index 6).
    let ok_toml = "[dependencies]\nrvisor-kernel-core = { workspace = true }\n";
    assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, ok_toml).is_ok());
    let bad_dag = "[dependencies]\nrvisor-kernel-mm = { workspace = true }\n";
    assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, bad_dag).is_err());
    // dev-dependencies are exempt from runtime DAG checks.
    let dev_dep_toml = "[dev-dependencies]\nrvisor-kernel-platform = { workspace = true }\n[target.'cfg(unix)'.dev-dependencies]\nrvisor-kernel-mm = { workspace = true }\n";
    assert!(check_kernel_dag_toml(Path::new("Cargo.toml"), 3, dev_dep_toml).is_ok());

    // Dotted keys, inline comments, target build-dependencies, subtables, renamed packages,
    // multi-line arrays, and metadata non-match edge cases.
    let dotted = "[dependencies] # runtime\nrvisor-kernel-mm.workspace = true\n";
    assert!(depends_on_crate(dotted, "rvisor-kernel-mm"));

    let target_build = "[target.'cfg(target_os = \"linux\")'.build-dependencies] # linux\n\"rvisor-kernel-mm\" = { workspace = true }\n";
    assert!(depends_on_crate(target_build, "rvisor-kernel-mm"));

    let subtable = "[dependencies.rvisor-kernel-platform]\nworkspace = true\n";
    assert!(depends_on_crate(subtable, "rvisor-kernel-platform"));

    let renamed_inline =
        "[dependencies]\nplat = { package = \"rvisor-kernel-platform\", workspace = true }\n";
    assert!(depends_on_crate(renamed_inline, "rvisor-kernel-platform"));

    let renamed_subtable =
        "[target.'cfg(unix)'.dependencies.plat]\npackage = \"rvisor-kernel-mm\"\n";
    assert!(depends_on_crate(renamed_subtable, "rvisor-kernel-mm"));

    let multiline_array = "[dependencies]\nfoo = { version = \"1\", features = \n[\"a\"] }\nrvisor-kernel-mm = { workspace = true }\n";
    assert!(depends_on_crate(multiline_array, "rvisor-kernel-mm"));

    let metadata_false_positive =
        "[package.metadata.foo.dependencies]\nrvisor-kernel-platform = true\n";
    assert!(!depends_on_crate(
        metadata_false_positive,
        "rvisor-kernel-platform"
    ));

    let after_array_table = "[dependencies]\nfoo = { workspace = true }\n[[bin]]\nname = \"rvisor-kernel-mm\"\npackage = \"rvisor-kernel-platform\"\n";
    assert!(!depends_on_crate(
        after_array_table,
        "rvisor-kernel-platform"
    ));
}

#[test]
fn forbid_unsafe_scanner_handles_long_headers_and_comments() {
    let mut long_header = String::new();
    for i in 0..25 {
        long_header.push_str(&format!("// Copyright line {i}\n"));
    }
    long_header.push_str("/* outer /* nested */ comment */\n");
    long_header.push_str("//! crate doc\n");
    long_header.push_str("#![doc = \"See ] and [ here\"]\n");
    long_header.push_str("#![doc = r#\"Raw [string] with ]\"#]\n");
    long_header.push_str("#![allow(\n // tracking [123\n dead_code\n)]\n");
    long_header.push_str("#![forbid(unsafe_code, missing_docs)]\nfn main() {}\n");
    assert!(has_forbid_unsafe_attr(&long_header));
    assert!(has_forbid_unsafe_attr("#![forbid(unsafe_code,)]\n"));

    assert!(!has_forbid_unsafe_attr(
        "// #![forbid(unsafe_code)]\nfn main() {}\n"
    ));
    assert!(!has_forbid_unsafe_attr(
        "/* unclosed comment #![forbid(unsafe_code)]\n"
    ));
    assert!(!has_forbid_unsafe_attr(
        "fn main() {}\n#![forbid(unsafe_code)]\n"
    ));
}

#[test]
fn collect_crate_roots_discovers_subdir_main_and_skips_helpers() {
    let dir = env::temp_dir().join(format!("xtask-roots-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src/bin/tool")).unwrap();
    fs::create_dir_all(dir.join("tests/common")).unwrap();
    fs::create_dir_all(dir.join("tests/suite")).unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    fs::write(dir.join("src/bin/tool/main.rs"), "").unwrap();
    fs::write(dir.join("tests/common/mod.rs"), "").unwrap();
    fs::write(dir.join("tests/suite/main.rs"), "").unwrap();
    fs::write(dir.join("tests/basic.rs"), "").unwrap();

    let roots = collect_crate_roots(&dir).unwrap();
    let rels: Vec<String> = roots
        .iter()
        .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned())
        .collect();
    let _ = fs::remove_dir_all(&dir);

    assert!(rels.contains(&"src/lib.rs".to_owned()));
    assert!(rels.contains(&"src/bin/tool/main.rs".to_owned()));
    assert!(rels.contains(&"tests/suite/main.rs".to_owned()));
    assert!(rels.contains(&"tests/basic.rs".to_owned()));
    assert!(!rels.contains(&"tests/common/mod.rs".to_owned()));
}

#[test]
fn workspace_dependency_rule_5_enforced() {
    let ok = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nfoo = { workspace = true, features = [\"a\"] }\nbar.workspace = true\nmulti1 = { workspace = true, features = [\n    \"a\",\n    \"b\",\n] }\nmulti2 = {\n    workspace = true,\n    features = [\"a\"],\n}\n[dev-dependencies.baz]\nworkspace = true\n";
    assert!(check_workspace_deps_toml(Path::new("Cargo.toml"), ok).is_ok());

    for bad in [
        "[dependencies]\nserde = \"1.0\"\n",
        "[dependencies]\nserde = { version = \"1.0\" }\n",
        "[dependencies]\nserde = {\n    version = \"1.0\",\n    features = [\"derive\"],\n}\n",
        "[dependencies]\nfoo = { version = \"1.0\", features = [\"a\", \"x, workspace = true, y\"] }\n",
        "[dev-dependencies]\nfoo = { path = \"../foo\" }\n",
        "[build-dependencies]\nbar = { git = \"https://example.com/bar\" }\n",
        "[dependencies.baz]\nversion = \"0.1\"\n",
        "[target.'cfg(unix)'.dependencies]\nlibc.version = \"0.2\"\n",
    ] {
        assert!(
            check_workspace_deps_toml(Path::new("Cargo.toml"), bad).is_err(),
            "expected Rule 5 violation for:\n{bad}"
        );
    }
}

#[test]
fn toolchain_dockerfile_alignment_check_works() {
    let tc = "[toolchain]\nchannel = \"1.100.0\"\ncomponents = [\"rustfmt\"]\n";
    let df_ok = "FROM rust:1.100.0-slim-bookworm\nWORKDIR /work\n";
    let df_platform =
        "FROM --platform=linux/arm64 rust:1.100.0-slim-bookworm AS builder\nWORKDIR /work\n";
    let df_bad = "FROM rust:1.96-slim-bookworm\nWORKDIR /work\n";
    assert!(check_toolchain_dockerfile_match(tc, df_ok).is_ok());
    assert!(check_toolchain_dockerfile_match(tc, df_platform).is_ok());
    assert!(check_toolchain_dockerfile_match(tc, df_bad).is_err());
    assert!(check_toolchain_dockerfile_match("channel = \"\"\n", df_ok).is_err());

    let gpu_ok = "FROM almalinux:8\nARG RUST_TOOLCHAIN=1.100.0\n";
    let gpu_quoted = "FROM almalinux:8\nARG RUST_TOOLCHAIN=\"1.100.0\"\n";
    let gpu_bad = "FROM almalinux:8\nARG RUST_TOOLCHAIN=1.96.0\n";
    let gpu_missing = "FROM almalinux:8\n";
    assert!(
        check_toolchain_arg_dockerfile_match(tc, gpu_ok, gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE)
            .is_ok()
    );
    assert!(
        check_toolchain_arg_dockerfile_match(
            tc,
            gpu_quoted,
            gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
        )
        .is_ok()
    );
    assert!(
        check_toolchain_arg_dockerfile_match(
            tc,
            gpu_bad,
            gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
        )
        .is_err()
    );
    assert!(
        check_toolchain_arg_dockerfile_match(
            tc,
            gpu_missing,
            gpu_checkpoint::GPU_CHECKPOINT_DOCKERFILE
        )
        .is_err()
    );
    verify_toolchain_alignment(&workspace_root()).unwrap();
}

#[test]
fn binary_version_tag_matches_rvisor_protocol() {
    verify_binary_version_alignment(&workspace_root()).unwrap();
    assert!(
        check_binary_version_tag_match("pub const BINARY_VERSION_TAG: &str = \"v1\";\n", "v1")
            .is_ok()
    );
    assert!(
        check_binary_version_tag_match("pub const BINARY_VERSION_TAG: &str = \"v2\";\n", "v1")
            .is_err()
    );
    assert!(check_binary_version_tag_match("// missing\n", "v1").is_err());
}
