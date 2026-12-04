//! Pure-Rust WebAssembly binary generator for built-in (`pack`, `spread`) and
//! adversarial containment-test plugins (`infinite_loop`, `oom`, `hostile_bypass`).
//!
//! Avoids adding a `wat` / `wasm-encoder` external dependency while emitting real,
//! spec-compliant WebAssembly 1.0 MVP binaries validated and JIT-compiled by
//! `wasmtime::Module::new`.

mod adversarial;
mod builder;
mod policy;
mod policy_candidate;

pub use adversarial::{build_hostile_bypass_wasm, build_infinite_loop_wasm, build_oom_plugin_wasm};
pub use policy::{build_pack_plugin_wasm, build_spread_plugin_wasm};
