#![forbid(unsafe_code)]

//! Integration and unit tests for the per-job worker lifecycle seam
//! (`JobLifecycleHook`, `JobSpawnContext`) and cgroup v2 isolation (`CgroupV2Hook`,
//! issue #464).

mod cgroup_telemetry;
mod cgroup_v2;
mod harness;
mod lifecycle_hooks;
mod restart_recovery;
