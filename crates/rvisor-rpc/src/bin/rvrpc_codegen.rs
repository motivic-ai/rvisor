#![forbid(unsafe_code)]

//! CLI entry point for `rvrpc-codegen`: generates Rust and pure-Python stubs
//! from a single TOML RPC schema file (`schema/rvisor_edge.toml`).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut schema_path: Option<PathBuf> = None;
    let mut rust_out: Option<PathBuf> = None;
    let mut python_out: Option<PathBuf> = None;
    let mut wire_crate = String::from("crate::wire");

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
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    let schema_path = schema_path.unwrap_or_else(|| PathBuf::from("schema/rvisor_edge.toml"));
    let raw = fs::read_to_string(&schema_path).unwrap_or_else(|e| {
        eprintln!("failed to read `{}`: {e}", schema_path.display());
        process::exit(1);
    });
    let schema = rvisor_rpc::codegen::parse_schema(&raw).unwrap_or_else(|e| {
        eprintln!("schema parse error: {e}");
        process::exit(1);
    });

    if let Some(out) = rust_out {
        if let Some(p) = out.parent()
            && !p.as_os_str().is_empty()
        {
            fs::create_dir_all(p).expect("create rust-out parent dir");
        }
        let code = rvisor_rpc::codegen::emit_rust_with_wire_path(&schema, &wire_crate);
        fs::write(&out, code).expect("write generated rust");
        eprintln!("generated Rust stubs: {}", out.display());
    }
    if let Some(out) = python_out {
        if let Some(p) = out.parent()
            && !p.as_os_str().is_empty()
        {
            fs::create_dir_all(p).expect("create python-out parent dir");
        }
        let code = rvisor_rpc::codegen::emit_python(&schema);
        fs::write(&out, code).expect("write generated python");
        eprintln!("generated Python stubs: {}", out.display());
    }
}
