#![forbid(unsafe_code)]

//! Regional stateless L3/L4 edge router, cross-region hairpin relay (L10),
//! egress port-block allocator (T10), shared-IPv4 port-443 SNI TCP proxy tier (T7b),
//! and resumable exec/PTY control stream router (T7c).

pub mod api_client;
pub mod attach_proxy;
pub mod blackout;
pub mod cli;
pub mod control_stream;
pub mod crypto;
pub mod load_report;
pub mod location_directory;
pub mod packet;
pub mod port_blocks;
pub mod proxy_tier;
pub mod router;
pub mod service_domains;
pub mod service_router;
mod service_router_tun;
pub mod sni_proxy;
pub mod svid_mtls;
pub mod tun_uplink;
pub mod tunnel;

pub use crate::cli::run_cli;
pub use crate::service_router::DEFAULT_SERVICE_AUTH_REQUIRED;
