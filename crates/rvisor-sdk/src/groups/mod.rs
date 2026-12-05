//! `JobGroup` gang scheduling, locality affinity, and GPU topology affinity client & types (`#2901`).

mod client;
pub mod types;

pub use types::{
    CreateJobGroupRequest, DEFAULT_GROUP_MASTER_PORT, DeleteJobGroupResponse, GpuAffinitySpec,
    GpuInterconnectTier, GroupFateSharing, GroupLocality, GroupPlacementMode, JobGroupInfo,
    JobGroupListResponse, JobGroupMember, MAX_GROUP_WORLD_SIZE, group_master_addr,
    group_member_alias, group_rendezvous_env, is_valid_group_name, validate_group_id,
};
