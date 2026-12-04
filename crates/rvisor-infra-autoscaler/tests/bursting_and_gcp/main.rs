#![forbid(unsafe_code)]

//! Integration tests for `GcpSpotDriver`, multi-cloud metadata preemption parsers, and
//! `BurstingCloudRouter` (Part of #687, Sections 3 & 4).

mod harness;

mod bursting_router;
mod gcp_driver_and_metadata;
