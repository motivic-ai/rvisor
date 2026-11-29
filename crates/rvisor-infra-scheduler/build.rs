#![forbid(unsafe_code)]

//! Build-time generator for one-file-per-item built-in scheduler filter stages (Repo Rule 6).
//!
//! Scans `src/stages/*.rs` (excluding `mod.rs` and `_`-prefixed helper files) in
//! deterministic filename order and emits `$OUT_DIR/stages_generated.rs` with:
//! 1. One `#[path = "..."] mod <name>;` declaration per stage file (no hand-maintained list).
//! 2. Compile-time `const` checks that fail compilation on zero stage IDs or duplicate
//!    `STAGE_ID`, `PRIORITY`, or `STAGE_NAME` values across stages.
//! 3. `BUILTIN_STAGES`: compile-time priority-ordered dispatch table executed before any plugin.

#[path = "stage_codegen.rs"]
mod stage_codegen;

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let stages_dir = manifest_dir.join("src").join("stages");
    println!("cargo:rerun-if-changed={}", stages_dir.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=stage_codegen.rs");

    let modules = stage_codegen::collect_stage_modules(&stages_dir);
    for m in &modules {
        println!(
            "cargo:rerun-if-changed={}",
            stages_dir.join(format!("{m}.rs")).display()
        );
    }

    let code = stage_codegen::generate_stages_code(&stages_dir, &modules);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join("stages_generated.rs"), code)
        .expect("failed to write stages_generated.rs");
}
