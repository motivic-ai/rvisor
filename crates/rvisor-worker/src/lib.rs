#![forbid(unsafe_code)]

//! Per-machine worker bundle supervisor (`rvisor-worker`, Package N4):
//! single-bundle personality dispatch, fast host probe, one-round-trip `join`,
//! batched `spawn` with independent per-item admission/readiness replies,
//! `LeaderTerm`/`LeaseTerm`/`PlacementEpoch` fencing, cancellation tombstones,
//! termination routing, drain handling, and restart-surviving atomic journal.

// Link `rvisor-blob` and `rvisor-ring` into the worker bundle; daemon personality
// crates (`rvisor-worker-pager`, `rvisor-worker-switch`, `rvisor-warden-gpuio`)
// are invoked directly from `cli::main_entry`.
use rvisor_blob as _;
use rvisor_ring as _;

pub mod cli;
pub mod journal;
pub mod probe;
pub mod supervisor;
pub mod wire;
pub mod worker;

pub use cli::{CliAction, Personality, WorkerConfig, main_entry, parse_args};
pub use probe::{ProbeOptions, probe_host};
pub use worker::JoinTrace;
