#![forbid(unsafe_code)]

//! Empirical benchmark harness for Issue #101:
//! Shared-address port-443 proxy tier architectures + off-the-shelf HAProxy comparator.

pub mod backend;
pub mod bench_s0;
pub mod haproxy;
pub mod proxies;
pub mod proxy_v2;
pub mod tls;
