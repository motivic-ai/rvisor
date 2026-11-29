#![forbid(unsafe_code)]

//! Build-time generator for one-file-per-item multi-arch syscall registration (repo rule 6).
//!
//! Scans `src/sys/*.rs` (excluding `mod.rs` and `_`-prefixed helper files) in
//! deterministic filename order and generates `$OUT_DIR/sys_generated.rs` with:
//! 1. One `mod <name>;` declaration per file (no hand-maintained shared list).
//! 2. Compile-time `SYSCALL_TABLE_ARM64` and `SYSCALL_TABLE_X86_64` arrays,
//!    always generated and const-checked on every host architecture.
//! 3. Active-architecture `SYSCALL_TABLE` alias and `REGISTERED_SYSCALLS` slice.
//! 4. Compile-time `const` assertions rejecting out-of-range or duplicate syscall numbers.

#[path = "codegen.rs"]
mod codegen;

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let sys_dir = manifest_dir.join("src").join("sys");
    println!("cargo:rerun-if-changed={}", sys_dir.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=codegen.rs");

    let modules = codegen::collect_item_modules(&sys_dir);
    for m in &modules {
        println!(
            "cargo:rerun-if-changed={}",
            sys_dir.join(format!("{m}.rs")).display()
        );
    }

    let code = codegen::generate_dispatch_code(&sys_dir, &modules);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join("sys_generated.rs"), code).expect("failed to write sys_generated.rs");
}
