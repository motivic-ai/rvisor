//! Netfilter-style hotpluggable hook chains with declarative whole-chain CAS
//! swap, Wasmtime fuel-metered [`WasmHook`] execution, non-deletable built-in
//! terminal fallbacks, and non-overridable guardrails (`#687` Section 5).
//!
//! Design properties:
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]`).
//! - Immutable [`HookChain`] snapshots behind [`HookChainHandle`] with
//!   monotonic `chain_epoch: u64` and deterministic SHA-256 `chain_hash: [u8; 32]`.
//! - Every chain carries a mandatory, non-deletable [`TerminalFallback`] and a
//!   non-overridable [`Guardrail`] that validates hook actions before returning.
//! - Built-in placement fallback uses moving-trunk packing for non-bursting jobs
//!   and deterministic Power-of-k-Choices (`Po(k)C`) spread with an injectable
//!   seed for bursting jobs.

use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_protocol::{JobId, WorkerId};
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Instance, Module, Store, StoreLimits, StoreLimitsBuilder, Trap, TypedFunc};

use crate::bursting::{
    JobPlacementConstraints, OomContext, OomEvictionDecision, UsageEstimator, WorkerCapacityLedger,
    WorkerOomCore, is_oom_eviction_allowed,
};
use crate::plugin::shared_wasmtime_engine;

/// Default per-call fuel budget for [`WasmHook`] invocations.
pub const DEFAULT_WASM_HOOK_FUEL: u64 = 100_000;

/// Maximum linear memory permitted inside a [`WasmHook`] store (1 MiB).
pub const MAX_WASM_HOOK_MEMORY_BYTES: usize = 1024 * 1024;

/// Default `k` for Power-of-k-Choices (`Po(k)C`) spread on bursting jobs.
pub const DEFAULT_POKC_K: usize = 4;

/// Verdict returned by a single [`Hook`] after its `match_predicate` succeeds.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HookVerdict<Action> {
    /// Terminate chain evaluation with this proposed action (subject to guardrail).
    Action(Action),
    /// Fall through to the next hook in the chain (or the terminal fallback).
    Continue,
}

/// Netfilter-style policy hook: `match_predicate(&Ctx) -> bool` gates `evaluate(&Ctx)`.
pub trait Hook<Ctx, Action>: Send + Sync {
    /// Stable identifier included in the chain's deterministic SHA-256 hash.
    fn id(&self) -> &str;

    /// Optional version/content fingerprint mixed into the chain's SHA-256 hash.
    fn content_fingerprint(&self) -> &[u8] {
        &[]
    }

    /// Fast predicate deciding whether this hook applies to `ctx`.
    fn match_predicate(&self, ctx: &Ctx) -> bool;

    /// Evaluates the hook when `match_predicate` returned `true`.
    fn evaluate(&self, ctx: &Ctx) -> HookVerdict<Action>;
}

/// Mandatory, non-deletable terminal fallback executed whenever all hooks return
/// `Continue`, trap, or are rejected by the chain's [`Guardrail`].
pub trait TerminalFallback<Ctx, Action>: Send + Sync {
    fn id(&self) -> &str;
    fn evaluate(&self, ctx: &Ctx) -> Action;
}

/// Non-overridable guardrail checking whether a hook's proposed `Action` is
/// permissible for `Ctx`. If `validate` returns `false`, the hook's action is
/// discarded and evaluation continues to subsequent hooks / terminal fallback.
pub trait Guardrail<Ctx, Action>: Send + Sync {
    fn id(&self) -> &str;
    fn validate(&self, ctx: &Ctx, action: &Action) -> bool;
}

/// Permissive guardrail for chains without domain-specific action restrictions.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopGuardrail;

impl<Ctx, Action> Guardrail<Ctx, Action> for NoopGuardrail {
    fn id(&self) -> &str {
        "noop_guardrail"
    }

    fn validate(&self, _ctx: &Ctx, _action: &Action) -> bool {
        true
    }
}

/// Outcome of evaluating a [`HookChain`] against a single context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChainEvalOutcome<Action> {
    pub action: Action,
    /// Index of the hook that produced the accepted action, or `None` if the
    /// built-in terminal fallback ran.
    pub matched_hook_index: Option<usize>,
    /// `true` when the built-in terminal fallback produced `action`.
    pub used_terminal_fallback: bool,
    /// Number of hook actions rejected by the non-overridable guardrail.
    pub guardrail_rejected_count: usize,
    /// Number of hook `match_predicate` checks executed during this evaluation.
    pub checks_executed: usize,
    /// Monotonic chain epoch observed by this evaluation.
    pub chain_epoch: u64,
}

/// Immutable Netfilter-style hook chain with a mandatory terminal fallback and
/// non-overridable guardrail.
pub struct HookChain<Ctx, Action> {
    hooks: Vec<Arc<dyn Hook<Ctx, Action>>>,
    terminal_fallback: Arc<dyn TerminalFallback<Ctx, Action>>,
    guardrail: Arc<dyn Guardrail<Ctx, Action>>,
    chain_hash: [u8; 32],
}

impl<Ctx, Action> HookChain<Ctx, Action> {
    /// Builds an immutable hook chain and computes its deterministic SHA-256 hash.
    pub fn new(
        hooks: Vec<Arc<dyn Hook<Ctx, Action>>>,
        terminal_fallback: Arc<dyn TerminalFallback<Ctx, Action>>,
        guardrail: Arc<dyn Guardrail<Ctx, Action>>,
    ) -> Self {
        let chain_hash = compute_chain_hash(&hooks, terminal_fallback.as_ref(), guardrail.as_ref());
        Self {
            hooks,
            terminal_fallback,
            guardrail,
            chain_hash,
        }
    }

    /// Number of hotpluggable hooks ahead of the terminal fallback.
    #[inline]
    pub fn hook_count(&self) -> usize {
        self.hooks.len()
    }

    /// Deterministic SHA-256 hash of the ordered hook list, fallback, and guardrail.
    #[inline]
    pub const fn chain_hash(&self) -> [u8; 32] {
        self.chain_hash
    }

    /// Evaluates the chain in order, enforcing the non-overridable guardrail and
    /// falling through to the mandatory terminal fallback.
    pub fn evaluate(&self, ctx: &Ctx, chain_epoch: u64) -> ChainEvalOutcome<Action> {
        let mut checks_executed = 0usize;
        let mut guardrail_rejected_count = 0usize;

        for (idx, hook) in self.hooks.iter().enumerate() {
            checks_executed += 1;
            if hook.match_predicate(ctx) {
                match hook.evaluate(ctx) {
                    HookVerdict::Action(action) => {
                        if self.guardrail.validate(ctx, &action) {
                            return ChainEvalOutcome {
                                action,
                                matched_hook_index: Some(idx),
                                used_terminal_fallback: false,
                                guardrail_rejected_count,
                                checks_executed,
                                chain_epoch,
                            };
                        }
                        guardrail_rejected_count += 1;
                    }
                    HookVerdict::Continue => {}
                }
            }
        }

        let action = self.terminal_fallback.evaluate(ctx);
        ChainEvalOutcome {
            action,
            matched_hook_index: None,
            used_terminal_fallback: true,
            guardrail_rejected_count,
            checks_executed,
            chain_epoch,
        }
    }
}

fn compute_chain_hash<Ctx, Action>(
    hooks: &[Arc<dyn Hook<Ctx, Action>>],
    terminal_fallback: &dyn TerminalFallback<Ctx, Action>,
    guardrail: &dyn Guardrail<Ctx, Action>,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rvisor-hook-chain-v1\0");
    hasher.update((hooks.len() as u64).to_le_bytes());
    for hook in hooks {
        let id = hook.id().as_bytes();
        hasher.update((id.len() as u64).to_le_bytes());
        hasher.update(id);
        let fp = hook.content_fingerprint();
        hasher.update((fp.len() as u64).to_le_bytes());
        hasher.update(fp);
    }
    let fb = terminal_fallback.id().as_bytes();
    hasher.update((fb.len() as u64).to_le_bytes());
    hasher.update(fb);
    let gr = guardrail.id().as_bytes();
    hasher.update((gr.len() as u64).to_le_bytes());
    hasher.update(gr);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Receipt returned on a successful declarative whole-chain CAS swap.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ChainSwapReceipt {
    pub previous_epoch: u64,
    pub new_epoch: u64,
    pub chain_hash: [u8; 32],
    pub hook_count: usize,
}

/// Error returned when a declarative whole-chain CAS swap fails.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChainSwapError {
    EpochMismatch { expected: u64, actual: u64 },
}

impl fmt::Display for ChainSwapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EpochMismatch { expected, actual } => {
                write!(
                    f,
                    "hook chain CAS epoch mismatch: expected {expected}, actual {actual}"
                )
            }
        }
    }
}

impl std::error::Error for ChainSwapError {}

struct ActiveChain<Ctx, Action> {
    epoch: u64,
    chain: Arc<HookChain<Ctx, Action>>,
}

/// Concurrency-safe handle supporting lock-free-style snapshot reads and
/// declarative whole-chain compare-and-swap (`expected_epoch` CAS).
pub struct HookChainHandle<Ctx, Action> {
    inner: Arc<RwLock<ActiveChain<Ctx, Action>>>,
}

impl<Ctx, Action> Clone for HookChainHandle<Ctx, Action> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<Ctx, Action> HookChainHandle<Ctx, Action> {
    /// Creates a new handle initialized at `epoch = 0`.
    pub fn new(initial_chain: HookChain<Ctx, Action>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(ActiveChain {
                epoch: 0,
                chain: Arc::new(initial_chain),
            })),
        }
    }

    /// Current monotonic chain epoch.
    pub fn epoch(&self) -> u64 {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).epoch
    }

    /// Deterministic SHA-256 hash of the currently active chain.
    pub fn chain_hash(&self) -> [u8; 32] {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .chain
            .chain_hash()
    }

    /// Number of hooks in the currently active chain.
    pub fn hook_count(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .chain
            .hook_count()
    }

    /// Acquires a point-in-time `(epoch, Arc<HookChain>)` snapshot and releases
    /// the read lock immediately so evaluation never blocks swaps or other readers.
    pub fn snapshot(&self) -> (u64, Arc<HookChain<Ctx, Action>>) {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        (guard.epoch, Arc::clone(&guard.chain))
    }

    /// Evaluates the currently active chain against `ctx`.
    pub fn evaluate(&self, ctx: &Ctx) -> ChainEvalOutcome<Action> {
        let (epoch, chain) = self.snapshot();
        chain.evaluate(ctx, epoch)
    }

    /// Atomically swaps the entire hook chain if and only if the current epoch
    /// equals `expected_epoch`. Increments `chain_epoch` and returns the new
    /// [`ChainSwapReceipt`].
    pub fn swap_chain(
        &self,
        expected_epoch: u64,
        new_chain: HookChain<Ctx, Action>,
    ) -> Result<ChainSwapReceipt, ChainSwapError> {
        self.swap_chain_arc(expected_epoch, Arc::new(new_chain))
    }

    /// Atomically swaps in a pre-built `Arc<HookChain>` (e.g., for zero-rebuild
    /// rollback to a previously captured [`Self::snapshot`]) if and only if the
    /// current epoch equals `expected_epoch`.
    pub fn swap_chain_arc(
        &self,
        expected_epoch: u64,
        new_chain: Arc<HookChain<Ctx, Action>>,
    ) -> Result<ChainSwapReceipt, ChainSwapError> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.epoch != expected_epoch {
            return Err(ChainSwapError::EpochMismatch {
                expected: expected_epoch,
                actual: guard.epoch,
            });
        }
        let new_epoch = guard.epoch.saturating_add(1);
        let chain_hash = new_chain.chain_hash();
        let hook_count = new_chain.hook_count();
        guard.epoch = new_epoch;
        guard.chain = new_chain;
        Ok(ChainSwapReceipt {
            previous_epoch: expected_epoch,
            new_epoch,
            chain_hash,
            hook_count,
        })
    }
}

/// Errors returned while compiling or instantiating a [`WasmHook`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WasmHookError {
    CompileFailed(String),
    InstantiateFailed(String),
    MissingExport(&'static str),
}

impl fmt::Display for WasmHookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CompileFailed(e) => write!(f, "wasm hook compile failed: {e}"),
            Self::InstantiateFailed(e) => write!(f, "wasm hook instantiate failed: {e}"),
            Self::MissingExport(name) => write!(f, "wasm hook missing export `{name}`"),
        }
    }
}

impl std::error::Error for WasmHookError {}

struct WasmHookStoreData {
    limits: StoreLimits,
}

struct WasmHookRuntime {
    store: Store<WasmHookStoreData>,
    match_fn: TypedFunc<(i64, i64), i32>,
    eval_fn: TypedFunc<(i64, i64), i64>,
}

impl WasmHookRuntime {
    fn instantiate(engine: &Engine, module: &Module) -> Result<Self, WasmHookError> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_WASM_HOOK_MEMORY_BYTES)
            .table_elements(256)
            .build();
        let mut store = Store::new(engine, WasmHookStoreData { limits });
        store.limiter(|data| &mut data.limits);
        store
            .set_fuel(DEFAULT_WASM_HOOK_FUEL)
            .map_err(|e| WasmHookError::InstantiateFailed(e.to_string()))?;

        let instance = Instance::new(&mut store, module, &[])
            .map_err(|e| WasmHookError::InstantiateFailed(e.to_string()))?;
        let match_fn = instance
            .get_typed_func::<(i64, i64), i32>(&mut store, "match_predicate")
            .map_err(|_| WasmHookError::MissingExport("match_predicate"))?;
        let eval_fn = instance
            .get_typed_func::<(i64, i64), i64>(&mut store, "evaluate")
            .map_err(|_| WasmHookError::MissingExport("evaluate"))?;

        Ok(Self {
            store,
            match_fn,
            eval_fn,
        })
    }
}

type EncodeCtxFn<Ctx> = Arc<dyn Fn(&Ctx) -> (i64, i64) + Send + Sync>;
type DecodeActionFn<Ctx, Action> = Arc<dyn Fn(&Ctx, i64) -> Option<Action> + Send + Sync>;

/// Wasmtime-backed [`Hook`] executing a compiled WebAssembly module with
/// deterministic per-call fuel metering.
///
/// Module ABI:
/// - `match_predicate(arg0: i64, arg1: i64) -> i32`: non-zero means matched.
/// - `evaluate(arg0: i64, arg1: i64) -> i64`: `< 0` means `Continue`; `>= 0`
///   is decoded via `decode_action`.
///
/// If a module traps (including `Trap::OutOfFuel`), the trap is contained cleanly
/// and the hook falls through (`false` / `HookVerdict::Continue`) without panicking.
pub struct WasmHook<Ctx, Action> {
    id: String,
    wasm_sha256: [u8; 32],
    fuel_budget: u64,
    engine: Engine,
    module: Module,
    runtime: Mutex<WasmHookRuntime>,
    encode_ctx: EncodeCtxFn<Ctx>,
    decode_action: DecodeActionFn<Ctx, Action>,
}

impl<Ctx, Action> WasmHook<Ctx, Action> {
    /// Compiles and instantiates a [`WasmHook`] on [`shared_wasmtime_engine`].
    pub fn compile(
        id: impl Into<String>,
        wasm_bytes: &[u8],
        fuel_budget: u64,
        encode_ctx: impl Fn(&Ctx) -> (i64, i64) + Send + Sync + 'static,
        decode_action: impl Fn(&Ctx, i64) -> Option<Action> + Send + Sync + 'static,
    ) -> Result<Self, WasmHookError> {
        let engine = shared_wasmtime_engine().clone();
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| WasmHookError::CompileFailed(e.to_string()))?;
        let runtime = WasmHookRuntime::instantiate(&engine, &module)?;
        let digest = Sha256::digest(wasm_bytes);
        let mut wasm_sha256 = [0u8; 32];
        wasm_sha256.copy_from_slice(&digest);

        Ok(Self {
            id: id.into(),
            wasm_sha256,
            fuel_budget: fuel_budget.max(1),
            engine,
            module,
            runtime: Mutex::new(runtime),
            encode_ctx: Arc::new(encode_ctx),
            decode_action: Arc::new(decode_action),
        })
    }

    fn reset_after_trap(&self, guard: &mut WasmHookRuntime) {
        if let Ok(fresh) = WasmHookRuntime::instantiate(&self.engine, &self.module) {
            *guard = fresh;
        }
    }
}

impl<Ctx: 'static, Action: 'static> Hook<Ctx, Action> for WasmHook<Ctx, Action> {
    fn id(&self) -> &str {
        &self.id
    }

    fn content_fingerprint(&self) -> &[u8] {
        &self.wasm_sha256
    }

    fn match_predicate(&self, ctx: &Ctx) -> bool {
        let (a0, a1) = (self.encode_ctx)(ctx);
        let mut guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if guard.store.set_fuel(self.fuel_budget).is_err() {
            return false;
        }
        let call_res = {
            let rt = &mut *guard;
            rt.match_fn.call(&mut rt.store, (a0, a1))
        };
        match call_res {
            Ok(v) => v != 0,
            Err(err) => {
                if err.downcast_ref::<Trap>().is_some() {
                    self.reset_after_trap(&mut guard);
                }
                false
            }
        }
    }

    fn evaluate(&self, ctx: &Ctx) -> HookVerdict<Action> {
        let (a0, a1) = (self.encode_ctx)(ctx);
        let mut guard = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        if guard.store.set_fuel(self.fuel_budget).is_err() {
            return HookVerdict::Continue;
        }
        let call_res = {
            let rt = &mut *guard;
            rt.eval_fn.call(&mut rt.store, (a0, a1))
        };
        match call_res {
            Ok(raw) if raw >= 0 => match (self.decode_action)(ctx, raw) {
                Some(action) => HookVerdict::Action(action),
                None => HookVerdict::Continue,
            },
            Ok(_) => HookVerdict::Continue,
            Err(err) => {
                if err.downcast_ref::<Trap>().is_some() {
                    self.reset_after_trap(&mut guard);
                }
                HookVerdict::Continue
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust minimal WebAssembly 1.0 module emitters for WasmHook
// ---------------------------------------------------------------------------

fn push_u32_leb(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_i64_leb(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_section(module: &mut Vec<u8>, id: u8, payload: &[u8]) {
    module.push(id);
    push_u32_leb(module, payload.len() as u32);
    module.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_u32_leb(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
}

fn assemble_hook_wasm(match_body: &[u8], eval_body: &[u8]) -> Vec<u8> {
    let mut module = Vec::with_capacity(128);
    // Magic + Version 1
    module.extend_from_slice(&[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]);

    // Type section (id=1):
    //   type 0: (i64, i64) -> i32
    //   type 1: (i64, i64) -> i64
    let type_sec = [
        0x02, // 2 types
        0x60, 0x02, 0x7E, 0x7E, 0x01, 0x7F, // (i64, i64) -> i32
        0x60, 0x02, 0x7E, 0x7E, 0x01, 0x7E, // (i64, i64) -> i64
    ];
    push_section(&mut module, 1, &type_sec);

    // Function section (id=3): func 0 -> type 0, func 1 -> type 1
    push_section(&mut module, 3, &[0x02, 0x00, 0x01]);

    // Export section (id=7): "match_predicate" -> func 0, "evaluate" -> func 1
    let mut export_sec = Vec::with_capacity(48);
    export_sec.push(0x02);
    push_name(&mut export_sec, "match_predicate");
    export_sec.extend_from_slice(&[0x00, 0x00]);
    push_name(&mut export_sec, "evaluate");
    export_sec.extend_from_slice(&[0x00, 0x01]);
    push_section(&mut module, 7, &export_sec);

    // Code section (id=10): 2 function bodies (each with 0 locals)
    let mut code_sec = Vec::with_capacity(match_body.len() + eval_body.len() + 16);
    code_sec.push(0x02);
    for body in [match_body, eval_body] {
        // 1 byte for 0 local declarations + body
        push_u32_leb(&mut code_sec, (body.len() + 1) as u32);
        code_sec.push(0x00);
        code_sec.extend_from_slice(body);
    }
    push_section(&mut module, 10, &code_sec);

    module
}

/// Emits a valid WebAssembly 1.0 hook module whose `match_predicate` returns `0`
/// (always falls through to the next hook / terminal fallback).
pub fn build_wasm_hook_never_match() -> Vec<u8> {
    // match_predicate: i32.const 0; end
    let match_body = [0x41, 0x00, 0x0B];
    // evaluate: i64.const -1; end
    let eval_body = [0x42, 0x7F, 0x0B];
    assemble_hook_wasm(&match_body, &eval_body)
}

/// Emits a valid WebAssembly 1.0 hook module whose `match_predicate(a0, a1)`
/// returns `a0 == match_arg0` and whose `evaluate(a0, a1)` returns `action_val`.
pub fn build_wasm_hook_select_constant(match_arg0: i64, action_val: i64) -> Vec<u8> {
    let mut match_body = Vec::with_capacity(16);
    // local.get 0; i64.const match_arg0; i64.eq; end
    match_body.extend_from_slice(&[0x20, 0x00, 0x42]);
    push_i64_leb(&mut match_body, match_arg0);
    match_body.extend_from_slice(&[0x51, 0x0B]);

    let mut eval_body = Vec::with_capacity(16);
    // i64.const action_val; end
    eval_body.push(0x42);
    push_i64_leb(&mut eval_body, action_val);
    eval_body.push(0x0B);

    assemble_hook_wasm(&match_body, &eval_body)
}

/// Emits an adversarial WebAssembly 1.0 hook module whose `match_predicate`
/// returns `1` and whose `evaluate` loops forever to verify `OutOfFuel` containment.
pub fn build_wasm_hook_infinite_loop() -> Vec<u8> {
    // match_predicate: i32.const 1; end
    let match_body = [0x41, 0x01, 0x0B];
    // evaluate: loop (void); br 0; end; i64.const 0; end
    let eval_body = [0x03, 0x40, 0x0C, 0x00, 0x0B, 0x42, 0x00, 0x0B];
    assemble_hook_wasm(&match_body, &eval_body)
}

// ---------------------------------------------------------------------------
// Scheduler placement & OOM built-in guardrails and terminal fallbacks
// ---------------------------------------------------------------------------

/// Sans-I/O context for evaluating a placement [`HookChain`].
pub struct BurstPlacementContext {
    pub job_id: JobId,
    pub constraints: JobPlacementConstraints,
    pub workers: Vec<WorkerCapacityLedger>,
    pub estimator: Arc<dyn UsageEstimator>,
    pub now_unix_ms: u64,
    /// Injectable deterministic PRNG seed for `Po(k)C` spread (never thread-local).
    pub rng_seed: u64,
}

/// Non-overridable placement guardrail enforcing [`WorkerCapacityLedger::check_hard_feasibility`].
#[derive(Copy, Clone, Debug, Default)]
pub struct PlacementHardGuardrail;

impl Guardrail<BurstPlacementContext, Option<WorkerId>> for PlacementHardGuardrail {
    fn id(&self) -> &str {
        "placement_hard_feasibility_guardrail"
    }

    fn validate(&self, ctx: &BurstPlacementContext, action: &Option<WorkerId>) -> bool {
        let Some(wid) = *action else {
            return true;
        };
        let Some(worker) = ctx.workers.iter().find(|w| w.profile.worker_id == wid) else {
            return false;
        };
        worker
            .check_hard_feasibility(&ctx.constraints, ctx.estimator.as_ref(), ctx.now_unix_ms)
            .is_ok()
    }
}

/// Deterministic SplitMix64 step (pure function, zero global state).
#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Non-deletable built-in placement terminal fallback (`#687` Section 5):
///
/// - **Non-bursting jobs**: moving-trunk packing (prefers the fullest hard-feasible
///   worker to consolidate capacity and leave large contiguous holes).
/// - **Bursting jobs**: deterministic Power-of-k-Choices (`Po(k)C`) spread using
///   the injectable `ctx.rng_seed` and `ctx.job_id` (picks the least-loaded among
///   `k` deterministically sampled hard-feasible workers).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BuiltinPlacementFallback {
    pub pokc_k: usize,
}

impl Default for BuiltinPlacementFallback {
    fn default() -> Self {
        Self {
            pokc_k: DEFAULT_POKC_K,
        }
    }
}

impl TerminalFallback<BurstPlacementContext, Option<WorkerId>> for BuiltinPlacementFallback {
    fn id(&self) -> &str {
        "builtin_moving_trunk_or_pokc_fallback"
    }

    fn evaluate(&self, ctx: &BurstPlacementContext) -> Option<WorkerId> {
        if ctx.constraints.gpu_count > 0 && ctx.constraints.gpu_exact_class.is_some() {
            return None;
        }
        let mut feasible = Vec::new();
        for w in &ctx.workers {
            if let Ok(snap) =
                w.check_hard_feasibility(&ctx.constraints, ctx.estimator.as_ref(), ctx.now_unix_ms)
            {
                feasible.push(snap);
            }
        }
        if feasible.is_empty() {
            return None;
        }

        if !ctx.constraints.is_bursting() {
            // Moving-trunk packing: pick the fullest feasible worker
            // (smallest effective_free_memory_mib, then smallest effective_free_cpu_millis,
            // then smallest worker_id).
            feasible
                .into_iter()
                .min_by_key(|s| {
                    (
                        s.effective_free_memory_mib,
                        s.effective_free_cpu_millis,
                        s.worker_id,
                    )
                })
                .map(|s| s.worker_id)
        } else {
            // Deterministic Power-of-k-Choices spread over feasible workers.
            // When `k >= feasible.len()`, inspect every feasible worker directly
            // to avoid degenerate duplicate draws.
            let n = feasible.len();
            let k = self.pokc_k.max(1);
            let mut best: Option<crate::bursting::WorkerLedgerSnapshot> = None;
            let mut consider = |cand: crate::bursting::WorkerLedgerSnapshot| {
                let cand_score = (
                    cand.psi_adjusted_free_memory_mib(),
                    cand.psi_adjusted_free_cpu_millis(),
                );
                let replace = match best {
                    None => true,
                    Some(cur) => {
                        let cur_score = (
                            cur.psi_adjusted_free_memory_mib(),
                            cur.psi_adjusted_free_cpu_millis(),
                        );
                        cand_score > cur_score
                            || (cand_score == cur_score && cand.worker_id < cur.worker_id)
                    }
                };
                if replace {
                    best = Some(cand);
                }
            };

            if k >= n {
                for cand in feasible {
                    consider(cand);
                }
            } else {
                let mut state = ctx.rng_seed.wrapping_mul(0x517C_C1B7_2722_0A95)
                    ^ ctx.job_id.sequence
                    ^ (u64::from(ctx.job_id.shard) << 48);

                for _ in 0..k {
                    state = splitmix64(state);
                    let idx = (state as usize) % n;
                    consider(feasible[idx]);
                }
            }
            best.map(|s| s.worker_id)
        }
    }
}

/// Non-overridable OOM guardrail enforcing [`is_oom_eviction_allowed`].
#[derive(Copy, Clone, Debug, Default)]
pub struct OomProtectionGuardrail;

impl Guardrail<OomContext, Option<OomEvictionDecision>> for OomProtectionGuardrail {
    fn id(&self) -> &str {
        "oom_non_bursting_on_demand_protection_guardrail"
    }

    fn validate(&self, ctx: &OomContext, action: &Option<OomEvictionDecision>) -> bool {
        match action {
            Some(decision) => is_oom_eviction_allowed(ctx, decision.job_id),
            None => ctx.needed_reclaim_mib == 0 || ctx.candidates.is_empty(),
        }
    }
}

/// Non-deletable built-in OOM terminal fallback wrapping [`WorkerOomCore`].
#[derive(Copy, Clone, Debug, Default)]
pub struct BuiltinOomFallback {
    pub core: WorkerOomCore,
}

impl TerminalFallback<OomContext, Option<OomEvictionDecision>> for BuiltinOomFallback {
    fn id(&self) -> &str {
        "builtin_worker_oom_core_fallback"
    }

    fn evaluate(&self, ctx: &OomContext) -> Option<OomEvictionDecision> {
        self.core.select_eviction_victim(ctx)
    }
}
