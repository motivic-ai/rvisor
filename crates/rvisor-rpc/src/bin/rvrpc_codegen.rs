#![forbid(unsafe_code)]

//! CLI entry point for `rvrpc-codegen`: generates Rust, Python, TypeScript, and OpenAPI
//! artifacts from single-source TOML schemas (`schema/rvisor_edge.toml` and
//! `schema/rvisor_http.toml`), and supports `--check` for zero-drift verification.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut schema_path: Option<PathBuf> = None;
    let mut rust_out: Option<PathBuf> = None;
    let mut python_out: Option<PathBuf> = None;
    let mut wire_crate = String::from("crate::wire");

    let mut http_schema_path: Option<PathBuf> = None;
    let mut http_rust_out: Option<PathBuf> = None;
    let mut http_python_out: Option<PathBuf> = None;
    let mut ts_out: Option<PathBuf> = None;
    let mut openapi_out: Option<PathBuf> = None;
    let mut check_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--schema" => {
                i += 1;
                schema_path = args.get(i).map(PathBuf::from);
            }
            "--rust-out" => {
                i += 1;
                rust_out = args.get(i).map(PathBuf::from);
            }
            "--python-out" => {
                i += 1;
                python_out = args.get(i).map(PathBuf::from);
            }
            "--wire-crate" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    wire_crate = v.clone();
                }
            }
            "--http-schema" => {
                i += 1;
                http_schema_path = args.get(i).map(PathBuf::from);
            }
            "--http-rust-out" => {
                i += 1;
                http_rust_out = args.get(i).map(PathBuf::from);
            }
            "--http-python-out" => {
                i += 1;
                http_python_out = args.get(i).map(PathBuf::from);
            }
            "--ts-out" => {
                i += 1;
                ts_out = args.get(i).map(PathBuf::from);
            }
            "--openapi-out" => {
                i += 1;
                openapi_out = args.get(i).map(PathBuf::from);
            }
            "--check" => {
                check_only = true;
            }
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    let mut drifted: Vec<String> = Vec::new();

    let rvrp_schema = if schema_path.is_some()
        || rust_out.is_some()
        || python_out.is_some()
        || (http_schema_path.is_none() && ts_out.is_none())
    {
        let path = schema_path.unwrap_or_else(|| PathBuf::from("schema/rvisor_edge.toml"));
        let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
            eprintln!("failed to read `{}`: {e}", path.display());
            process::exit(1);
        });
        Some(rvisor_rpc::codegen::parse_schema(&raw).unwrap_or_else(|e| {
            eprintln!("schema parse error: {e}");
            process::exit(1);
        }))
    } else {
        None
    };

    if let Some(schema) = &rvrp_schema {
        if let Some(out) = &rust_out {
            let code = rvisor_rpc::codegen::emit_rust_with_wire_path(schema, &wire_crate);
            write_or_check(out, &code, check_only, "Rust RVRP stubs", &mut drifted);
        }
        if let Some(out) = &python_out {
            let code = rvisor_rpc::codegen::emit_python(schema);
            write_or_check(out, &code, check_only, "Python RVRP stubs", &mut drifted);
        }
    }

    let need_http = http_schema_path.is_some()
        || http_rust_out.is_some()
        || http_python_out.is_some()
        || ts_out.is_some()
        || openapi_out.is_some();

    if need_http {
        let path = http_schema_path.unwrap_or_else(|| PathBuf::from("schema/rvisor_http.toml"));
        let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
            eprintln!("failed to read `{}`: {e}", path.display());
            process::exit(1);
        });
        let http_schema = rvisor_rpc::codegen::parse_http_schema(&raw).unwrap_or_else(|e| {
            eprintln!("HTTP schema parse error: {e}");
            process::exit(1);
        });

        if let Some(out) = &http_rust_out {
            let code = rvisor_rpc::codegen::emit_rust_http(&http_schema);
            write_or_check(out, &code, check_only, "Rust HTTP stubs", &mut drifted);
        }
        if let Some(out) = &http_python_out {
            let code = rvisor_rpc::codegen::emit_python_http(&http_schema);
            write_or_check(out, &code, check_only, "Python HTTP stubs", &mut drifted);
        }
        if let Some(out) = &ts_out {
            let code = rvisor_rpc::codegen::emit_typescript(&http_schema, rvrp_schema.as_ref());
            write_or_check(out, &code, check_only, "TypeScript SDK stubs", &mut drifted);
        }
        if let Some(out) = &openapi_out {
            let code = rvisor_rpc::codegen::emit_openapi(&http_schema);
            write_or_check(out, &code, check_only, "OpenAPI 3.1.0 spec", &mut drifted);
        }
    }

    if !drifted.is_empty() {
        eprintln!(
            "codegen drift detected in {} file(s):\n  - {}\nRe-run `rvrpc-codegen` without `--check` to regenerate.",
            drifted.len(),
            drifted.join("\n  - ")
        );
        process::exit(1);
    }
}

fn write_or_check(
    out: &Path,
    expected: &str,
    check_only: bool,
    label: &str,
    drifted: &mut Vec<String>,
) {
    if check_only {
        match fs::read_to_string(out) {
            Ok(actual) if actual == expected => {}
            Ok(actual) => {
                let first_diff = actual
                    .lines()
                    .zip(expected.lines())
                    .enumerate()
                    .find(|(_, (a, b))| a != b)
                    .map(|(idx, (a, b))| {
                        format!("line {} differs (actual: {a:?}, expected: {b:?})", idx + 1)
                    })
                    .unwrap_or_else(|| {
                        format!(
                            "length differs (actual {} bytes, expected {} bytes)",
                            actual.len(),
                            expected.len()
                        )
                    });
                drifted.push(format!("{} ({label}): {first_diff}", out.display()));
            }
            Err(e) => {
                drifted.push(format!(
                    "{} ({label}): missing or unreadable ({e})",
                    out.display()
                ));
            }
        }
        return;
    }

    if let Some(p) = out.parent()
        && !p.as_os_str().is_empty()
    {
        fs::create_dir_all(p).expect("create output parent dir");
    }
    fs::write(out, expected).expect("write generated artifact");
    eprintln!("generated {label}: {}", out.display());
}
