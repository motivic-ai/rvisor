#![forbid(unsafe_code)]

//! Data primitives service (`rvisor-infra-data`): `Ring`, `Queue`, `Dict`, `Counter`,
//! `Lock`, `RLock`, `RWLock`, and `Future`.

pub use rvisor_lease::FencingToken;
pub use rvisor_protocol::WireError;

/// Binary wire protocol magic bytes (`"RVDT"`).
pub const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";

/// Current wire protocol version.
pub const DATA_PROTO_VERSION: u16 = 1;

/// Oldest wire protocol version supported (`N` and `N - 1`).
pub const MIN_DATA_PROTO_VERSION: u16 = 1;
