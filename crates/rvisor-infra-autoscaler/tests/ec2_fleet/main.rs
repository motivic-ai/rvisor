#![forbid(unsafe_code)]

//! Integration tests for `AwsEc2FleetDriver` (Part of #687 §3, Roadmap Track B Step 9):
//! 1. Deterministic AWS SigV4 signing (with and without session token) and `Debug` redaction
//! 2. Real loopback mock EC2 Query API (`2016-11-15`) HTTP server (`127.0.0.1:0`, RAII `Drop`)
//!    testing `CreateFleet` (`Type=instant`), partial ICE fulfillment, `VcpuLimitExceeded`,
//!    paginated `DescribeInstances` with `rvisor:worker_id` tag extraction, and `TerminateInstances`
//! 3. End-to-end `AutoscalerCore` integration (`reconcile_startup`, scale-up, scale-down).

mod harness;

mod autoscaler_e2e;
mod sigv4_and_loopback;
mod xml_and_params;
