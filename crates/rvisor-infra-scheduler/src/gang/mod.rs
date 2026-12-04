//! `JobGroup` gang placement solver, GPU NUMA/PCIe/NVLink topology scoring, and
//! fate-sharing coordinator (`#2901`).

pub mod fate;
pub mod solver;
pub mod topology;

pub use fate::{GangFateAction, evaluate_member_exit};
pub use solver::{
    GangMemberAssignment, GangMemberReq, GangPlanOutcome, GangPlanRequest, GangRejectReason,
    GangSolver,
};
pub use topology::{topology_matches_job, topology_score};

#[cfg(test)]
mod tests;
