//! WebAssembly scheduler plugin host, linear-memory ABI, built-in `pack`/`spread`
//! compiled Wasm binaries, live atomic swap, shadow mode, replay, and decision traces (`M5 C4`).

pub mod abi;
pub mod host;
pub mod replay;
pub mod trace;
pub mod wasm_gen;

pub use abi::{
    ABI_EXCLUSION_LEN, ABI_OUT_LEN, ABI_REQUEST_LEN, ABI_RESERVATION_LEN, ABI_TRACE_LEN,
    BatchMemoryLayout, MAX_PLUGIN_MEMORY_BYTES, PLUGIN_ABI_VERSION,
};
pub use host::{
    BatchPlacementResult, CompiledPlugin, DEFAULT_FUEL_BUDGET, PluginError, PluginHost,
    PluginHostConfig, PluginInstance, builtin_pack_plugin, builtin_spread_plugin, compare_replay,
    place_batch_native, replay_batch_with_plugin, shared_wasmtime_engine,
};
pub use replay::{
    BatchPlacementRequest, PlacementDecision, RecordedBatch, RecordedWorker, ReplayDecodeError,
    ShadowDiffReport, ShadowMetrics, ShadowRequestDiff,
};
pub use trace::{
    BatchDecisionTrace, DECISION_TRACE_SCHEMA_VERSION, FallbackReason, RequestDecisionTrace,
    StageRejectionCounts, TraceDecodeError,
};
pub use wasm_gen::{
    build_hostile_bypass_wasm, build_infinite_loop_wasm, build_oom_plugin_wasm,
    build_pack_plugin_wasm, build_spread_plugin_wasm,
};
