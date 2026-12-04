//! Wasmtime engine singleton, built-in compiled plugins, and Wasm module validation.

use std::fmt;
use std::sync::OnceLock;

use wasmtime::{Config, Engine, Module};

use crate::plugin::wasm_gen::{build_pack_plugin_wasm, build_spread_plugin_wasm};

use super::PluginError;

/// Shared process-wide Wasmtime engine configured with fuel metering ON and multi-memory OFF.
pub fn shared_wasmtime_engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut cfg = Config::new();
        cfg.consume_fuel(true);
        cfg.wasm_multi_memory(false);
        Engine::new(&cfg).expect("initialize Wasmtime engine with fuel metering")
    })
}

/// Lazily compiled built-in `pack` plugin sharing [`shared_wasmtime_engine`].
pub fn builtin_pack_plugin() -> &'static CompiledPlugin {
    static PACK: OnceLock<CompiledPlugin> = OnceLock::new();
    PACK.get_or_init(|| {
        CompiledPlugin::compile_on_engine(
            shared_wasmtime_engine().clone(),
            "pack",
            1,
            &build_pack_plugin_wasm(),
        )
        .expect("compile built-in pack.wasm")
    })
}

/// Lazily compiled built-in `spread` plugin sharing [`shared_wasmtime_engine`].
pub fn builtin_spread_plugin() -> &'static CompiledPlugin {
    static SPREAD: OnceLock<CompiledPlugin> = OnceLock::new();
    SPREAD.get_or_init(|| {
        CompiledPlugin::compile_on_engine(
            shared_wasmtime_engine().clone(),
            "spread",
            1,
            &build_spread_plugin_wasm(),
        )
        .expect("compile built-in spread.wasm")
    })
}

/// Pre-compiled, immutable WebAssembly plugin module ready for zero-downtime instantiation.
#[derive(Clone)]
pub struct CompiledPlugin {
    name: String,
    version: u64,
    pub(super) engine: Engine,
    pub(super) module: Module,
    has_mutable_state: bool,
}

impl fmt::Debug for CompiledPlugin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPlugin")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("has_mutable_state", &self.has_mutable_state)
            .finish()
    }
}

impl CompiledPlugin {
    /// Compile raw `.wasm` bytes using the shared fuel-metered Wasmtime engine.
    pub fn compile(name: impl Into<String>, wasm_bytes: &[u8]) -> Result<Self, PluginError> {
        Self::compile_on_engine(shared_wasmtime_engine().clone(), name, 1, wasm_bytes)
    }

    /// Compile raw `.wasm` bytes on a specific [`Engine`].
    pub fn compile_on_engine(
        engine: Engine,
        name: impl Into<String>,
        version: u64,
        wasm_bytes: &[u8],
    ) -> Result<Self, PluginError> {
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| PluginError::CompileFailed(e.to_string()))?;
        // Validate required exports up front before entering any hot path.
        let mut has_memory = false;
        let mut has_place = false;
        for exp in module.exports() {
            match exp.name() {
                "memory" => has_memory = true,
                "place" => has_place = true,
                _ => {}
            }
        }
        if !has_memory {
            return Err(PluginError::MissingExport("memory"));
        }
        if !has_place {
            return Err(PluginError::MissingExport("place"));
        }
        let has_mutable_state = detect_mutable_globals_or_tables(wasm_bytes);
        Ok(Self {
            name: name.into(),
            version,
            engine,
            module,
            has_mutable_state,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Returns `true` if the Wasm module declares any table or mutable global that could
    /// retain state across calls unless re-instantiated.
    pub fn has_mutable_state(&self) -> bool {
        self.has_mutable_state
    }

    pub fn with_version(&self, version: u64) -> Self {
        Self {
            name: self.name.clone(),
            version,
            engine: self.engine.clone(),
            module: self.module.clone(),
            has_mutable_state: self.has_mutable_state,
        }
    }
}

/// Inspect a validated WebAssembly binary's Table (id 4) and Global (id 6) sections to
/// detect whether the module can retain mutable non-linear-memory state across calls.
/// Conservative on unrecognized encodings (returns `true` so the host resets the instance).
fn detect_mutable_globals_or_tables(bytes: &[u8]) -> bool {
    fn read_uleb32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
        let mut val = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = *bytes.get(*pos)?;
            *pos += 1;
            val |= ((b & 0x7F) as u32).checked_shl(shift)?;
            if (b & 0x80) == 0 {
                return Some(val);
            }
            shift += 7;
        }
        None
    }

    fn skip_sleb(bytes: &[u8], pos: &mut usize, max_bytes: usize) -> Option<()> {
        for _ in 0..max_bytes {
            let b = *bytes.get(*pos)?;
            *pos += 1;
            if (b & 0x80) == 0 {
                return Some(());
            }
        }
        None
    }

    if bytes.len() < 8 || &bytes[..8] != b"\0asm\x01\x00\x00\x00" {
        return true;
    }
    let mut pos = 8usize;
    while pos < bytes.len() {
        let sec_id = bytes[pos];
        pos += 1;
        let Some(sec_len) = read_uleb32(bytes, &mut pos) else {
            return true;
        };
        let Some(sec_end) = pos.checked_add(sec_len as usize) else {
            return true;
        };
        if sec_end > bytes.len() {
            return true;
        }
        let sec = &bytes[pos..sec_end];
        match sec_id {
            // Table section: any table can be mutated via `table.set`/`table.grow`.
            4 => {
                let mut sp = 0usize;
                match read_uleb32(sec, &mut sp) {
                    Some(0) => {}
                    _ => return true,
                }
            }
            // Global section: reject/flag any mutable global (`mut == 1`) or complex init expr.
            6 => {
                let mut sp = 0usize;
                let Some(count) = read_uleb32(sec, &mut sp) else {
                    return true;
                };
                for _ in 0..count {
                    let Some(&_valtype) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    let Some(&mutability) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    if mutability != 0 {
                        return true;
                    }
                    // Skip simple constant init expression terminated by `0x0B` (`end`).
                    let Some(&op) = sec.get(sp) else {
                        return true;
                    };
                    sp += 1;
                    match op {
                        0x41 => {
                            if skip_sleb(sec, &mut sp, 5).is_none() {
                                return true;
                            }
                        }
                        0x42 => {
                            if skip_sleb(sec, &mut sp, 10).is_none() {
                                return true;
                            }
                        }
                        0x43 => {
                            sp = sp.saturating_add(4);
                        }
                        0x44 => {
                            sp = sp.saturating_add(8);
                        }
                        0x23 => {
                            if read_uleb32(sec, &mut sp).is_none() {
                                return true;
                            }
                        }
                        0xD0 => {
                            sp = sp.saturating_add(1);
                        }
                        _ => return true,
                    }
                    if sec.get(sp) != Some(&0x0B) {
                        return true;
                    }
                    sp += 1;
                }
            }
            _ => {}
        }
        pos = sec_end;
    }
    false
}
