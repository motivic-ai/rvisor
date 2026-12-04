#![forbid(unsafe_code)]

//! End-to-end integration tests for `rvisor_worker::image_build` (`JobKind::ImageBuild`
//! execution bridge over `rvisor_image::ImageBuildExecutor`).

mod harness;
mod runner_lifecycle;
mod spec_and_receipts;
mod step_sandbox_errors;
mod step_sandbox_execution;
mod step_sandbox_validation;
#[cfg(unix)]
mod warden_step_sandbox_args;
#[cfg(unix)]
mod warden_step_sandbox_lifecycle;
