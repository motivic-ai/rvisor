//! Central registry of every 4-byte `RV*` binary magic constant across the rvisor workspace.
//!
//! Every persisted format, wire protocol, and handover envelope registers its 4-byte ASCII magic
//! here so collisions are caught at test time by [`ALL_MAGICS`].

// ── Shared protocol & RPC ────────────────────────────────────────────────────────────────────────

/// Worker and warden binary control frame magic (`rvisor-protocol`, `"RVSP"`).
pub const FRAME_MAGIC: [u8; 4] = *b"RVSP";
/// Signed capability grant (`DataGrant`) wire magic (`rvisor-protocol`, `"RVDG"`).
pub const DATA_GRANT_MAGIC: [u8; 4] = *b"RVDG";
/// `rvisor-rpc` binary framing magic (`rvisor-rpc`, `"RVRP"`).
pub const RVRP_MAGIC: [u8; 4] = *b"RVRP";

// ── Blob & image formats ─────────────────────────────────────────────────────────────────────────

/// Index-blob envelope magic (`rvisor-blob`, `"RVIX"`).
pub const ENVELOPE_MAGIC: [u8; 4] = *b"RVIX";
/// Framed compressed/chunked blob magic (`rvisor-blob`, `"RVFB"`).
pub const FRAMED_BLOB_MAGIC: [u8; 4] = *b"RVFB";
/// Leaf manifest payload magic (`rvisor-blob`, `"RVLM"`).
pub const LEAF_MANIFEST_MAGIC: [u8; 4] = *b"RVLM";
/// Extent tree payload magic (`rvisor-blob`, `"RVET"`).
pub const EXTENT_TREE_MAGIC: [u8; 4] = *b"RVET";
/// Blob-tier snapshot manifest payload magic (`rvisor-blob`, `"RVMF"`).
pub const BLOB_SNAPSHOT_MANIFEST_MAGIC: [u8; 4] = *b"RVMF";
/// Warden build manifest payload magic (`rvisor-blob`, `"RVWB"`).
pub const WARDEN_BUILD_MAGIC: [u8; 4] = *b"RVWB";
/// Cold-boot specification payload magic (`rvisor-blob`, `"RVCB"`).
pub const COLD_BOOT_SPEC_MAGIC: [u8; 4] = *b"RVCB";
/// Vivid microVM snapshot index payload magic (`rvisor-blob`, `"RVVV"`).
pub const VIVID_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVV";
/// Image build index payload magic (`rvisor-image`, `"RVBI"`).
pub const BUILD_INDEX_MAGIC: [u8; 4] = *b"RVBI";
/// Image manifest payload magic (`rvisor-image`, `"RVIM"`).
pub const IMAGE_MAGIC: [u8; 4] = *b"RVIM";
/// Image build receipt payload magic (`rvisor-image`, `"RVBR"`).
pub const IMAGE_BUILD_RECEIPT_MAGIC: [u8; 4] = *b"RVBR";
/// Image build specification payload magic (`rvisor-image` / `rvisor-worker`, `"RVBS"`).
pub const IMAGE_BUILD_SPEC_MAGIC: [u8; 4] = *b"RVBS";

// ── Control plane (log, membership, api, scheduler, autoscaler, registry, worker) ───────────────

/// Log control-plane RPC frame magic (`rvisor-infra-log`, `"RVSC"`).
pub const CONTROL_FRAME_MAGIC: [u8; 4] = *b"RVSC";
/// Raft RPC wire frame magic (`rvisor-infra-log`, `"RVRF"`).
pub const RAFT_FRAME_MAGIC: [u8; 4] = *b"RVRF";
/// Raft capability probe magic (`rvisor-infra-log` / `rvisor-infra-edge`, `"RVCP"`).
pub const RAFT_CAP_PROBE_MAGIC: [u8; 4] = *b"RVCP";
/// Raft WAL file magic (`rvisor-infra-log`, `"RVLW"`).
pub const RAFT_WAL_MAGIC: [u8; 4] = *b"RVLW";
/// Raft snapshot file magic (`rvisor-infra-log`, `"RVLS"`).
pub const RAFT_SNAPSHOT_MAGIC: [u8; 4] = *b"RVLS";
/// Request log WAL file magic (`rvisor-infra-log`, `"RVWL"`).
pub const LOG_WAL_MAGIC: [u8; 4] = *b"RVWL";
/// Request log snapshot file magic (`rvisor-infra-log`, `"RVSS"`).
pub const LOG_SNAPSHOT_MAGIC: [u8; 4] = *b"RVSS";
/// Replicated shard state-machine snapshot magic (`rvisor-infra-log`, `"RVSL"`).
pub const SHARD_SM_SNAP_MAGIC: [u8; 4] = *b"RVSL";
/// Membership RPC wire frame magic (`rvisor-infra-membership`, `"RVMB"`).
pub const MEMBERSHIP_FRAME_MAGIC: [u8; 4] = *b"RVMB";
/// Membership state-machine snapshot magic (`rvisor-infra-membership`, `"RVMS"`).
pub const MEMBERSHIP_SNAPSHOT_MAGIC: [u8; 4] = *b"RVMS";
/// Function store persisted entry magic (`rvisor-infra-api`, `"RVFN"`).
pub const FUNCTION_ENTRY_MAGIC: [u8; 4] = *b"RVFN";
/// Network policy specification magic (`rvisor-infra-api` / `rvisor-worker-switch`, `"RVNP"`).
pub const NET_POLICY_SPEC_MAGIC: [u8; 4] = *b"RVNP";
/// Autoscaler policy plugin codec magic (`rvisor-infra-autoscaler`, `"RVAS"`).
pub const AUTOSCALER_PLUGIN_MAGIC: [u8; 4] = *b"RVAS";
/// Scheduler plugin replay log magic (`rvisor-infra-scheduler`, `"RVPL"`).
pub const SCHEDULER_REPLAY_MAGIC: [u8; 4] = *b"RVPL";
/// Scheduler plugin trace log magic (`rvisor-infra-scheduler`, `"RVTR"`).
pub const SCHEDULER_TRACE_MAGIC: [u8; 4] = *b"RVTR";
/// Registry family state magic (`rvisor-infra-registry`, `"RVFM"`).
pub const REGISTRY_FAMILY_STATE_MAGIC: [u8; 4] = *b"RVFM";
/// Registry state magic (`rvisor-infra-registry`, `"RVRG"`).
pub const REGISTRY_STATE_MAGIC: [u8; 4] = *b"RVRG";
/// Worker local journal magic (`rvisor-worker`, `"RVWJ"`).
pub const WORKER_JOURNAL_MAGIC: [u8; 4] = *b"RVWJ";
/// Worker live-upgrade handover envelope magic (`rvisor-worker`, `"RVWU"`).
pub const WORKER_HANDOVER_ENVELOPE_MAGIC: [u8; 4] = *b"RVWU";
/// Worker live-upgrade handover ack magic (`rvisor-worker`, `"RVWA"`).
pub const WORKER_HANDOVER_ACK_MAGIC: [u8; 4] = *b"RVWA";

// ── Data & lease tier ────────────────────────────────────────────────────────────────────────────

/// Data service wire protocol frame magic (`rvisor-infra-data` / `rvisor-worker-data` / `rvisor-warden-data`, `"RVDT"`).
pub const DATA_FRAME_MAGIC: [u8; 4] = *b"RVDT";
/// Data service WAL magic (`rvisor-infra-data`, `"RVDW"`).
pub const DATA_WAL_MAGIC: [u8; 4] = *b"RVDW";
/// Data service snapshot magic (`rvisor-infra-data`, `"RVDS"`).
pub const DATA_SNAPSHOT_MAGIC: [u8; 4] = *b"RVDS";
/// Warden data session snapshot magic (`rvisor-warden-data`, `"RVWD"`).
pub const WARDEN_DATA_SNAPSHOT_MAGIC: [u8; 4] = *b"RVWD";
/// Worker-local shared-memory data ring IPC magic (`rvisor-worker-data` / `rvisor-warden-data`, `"RVDR"`).
pub const WORKER_DATA_MAGIC: [u8; 4] = *b"RVDR";
/// Lease engine command codec magic (`rvisor-lease`, `"RVLC"`).
pub const LEASE_COMMAND_MAGIC: [u8; 4] = *b"RVLC";
/// Lease engine snapshot codec magic (`rvisor-lease`, `"RVLE"`).
pub const LEASE_SNAPSHOT_MAGIC: [u8; 4] = *b"RVLE";

// ── Volume & pager tier ──────────────────────────────────────────────────────────────────────────

/// Shared-volume metadata RPC frame magic (`rvisor-infra-volume` / `rvisor-warden-volume` / `rvisor-worker-pager`, `"RVVM"`).
pub const VOLUME_FRAME_MAGIC: [u8; 4] = *b"RVVM";
/// Volume service WAL magic (`rvisor-infra-volume`, `"RVVW"`).
pub const VOLUME_WAL_MAGIC: [u8; 4] = *b"RVVW";
/// Volume service Raft snapshot magic (`rvisor-infra-volume`, `"RVVR"`).
pub const VOLUME_RAFT_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVR";
/// Warden volume mount snapshot magic (`rvisor-warden-volume`, `"RVVS"`).
pub const VOLUME_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVS";
/// Pager ring protocol magic (`rvisor-worker-pager`, `"RVPG"`).
pub const PAGER_PROTO_MAGIC: [u8; 4] = *b"RVPG";
/// Pager peer-to-peer stream magic (`rvisor-worker-pager`, `"RVPM"`).
pub const PAGER_PEER_STREAM_MAGIC: [u8; 4] = *b"RVPM";
/// Pager blob presence gossip magic (`rvisor-worker-pager`, `"RVPR"`).
pub const PAGER_PRESENCE_MAGIC: [u8; 4] = *b"RVPR";
/// Pager blob access profile magic (`rvisor-worker-pager`, `"RVBP"`).
pub const PAGER_BLOB_PROFILE_MAGIC: [u8; 4] = *b"RVBP";
/// Pager hot-set hint payload magic (`rvisor-worker-pager`, `"RVHH"`).
pub const HOT_SET_HINT_MAGIC: [u8; 4] = *b"RVHH";

// ── Shared-memory ring ───────────────────────────────────────────────────────────────────────────

/// Shared-memory ring header magic (`rvisor-ring`, `"RVSR"`).
pub const RING_MAGIC: [u8; 4] = *b"RVSR";
/// Ring pair handshake magic (`rvisor-ring`, `"RVHS"`).
pub const RING_HANDSHAKE_MAGIC: [u8; 4] = *b"RVHS";
/// Ring fd-passing header chunk magic (`rvisor-ring`, `"RVFD"`).
pub const RING_FDPASS_HEAD_MAGIC: [u8; 4] = *b"RVFD";
/// Ring fd-passing continuation chunk magic (`rvisor-ring`, `"RVFC"`).
pub const RING_FDPASS_CONT_MAGIC: [u8; 4] = *b"RVFC";

// ── Network (kernel-net, switch, edge) ───────────────────────────────────────────────────────────

/// Dataplane UDP tunnel header magic (`rvisor-infra-edge` / `rvisor-worker-switch`, `"RVTN"`).
pub const TUNNEL_MAGIC: [u8; 4] = *b"RVTN";
/// Edge raw attach proxy frame magic (`rvisor-infra-edge`, `"RVAT"`).
pub const RAW_ATTACH_MAGIC: [u8; 4] = *b"RVAT";
/// Edge port-block allocator snapshot magic (`rvisor-infra-edge`, `"RVPB"`).
pub const PORT_BLOCKS_SNAP_MAGIC: [u8; 4] = *b"RVPB";
/// Edge/switch tunnel key rotation frame magic (`rvisor-infra-edge`, `"RVKR"`).
pub const RVTN_KEY_ROTATION_MAGIC: [u8; 4] = *b"RVKR";
/// Virtual NIC packet frame magic (`rvisor-worker-switch`, `"RVNC"`).
pub const NIC_FRAME_MAGIC: [u8; 4] = *b"RVNC";
/// Virtual NIC hello negotiation magic (`rvisor-worker-switch`, `"RVNH"`).
pub const NIC_HELLO_MAGIC: [u8; 4] = *b"RVNH";
/// Switch policy state token magic (`rvisor-worker-switch`, `"RVST"`).
pub const SWITCH_STATE_TOKEN_MAGIC: [u8; 4] = *b"RVST";
/// Switch per-warden shm NIC handover magic (`rvisor-worker-switch`, `"RVSH"`).
pub const SHM_NIC_HANDOVER_MAGIC: [u8; 4] = *b"RVSH";
/// Switch live-upgrade shm handover magic (`rvisor-worker-switch`, `"RVSW"`).
pub const SWITCH_SHM_HANDOVER_MAGIC: [u8; 4] = *b"RVSW";
/// Switch live-upgrade envelope magic (`rvisor-worker-switch`, `"RVSU"`).
pub const SWITCH_UPGRADE_MAGIC: [u8; 4] = *b"RVSU";
/// Kernel net interface snapshot magic (`rvisor-kernel-net`, `"RVIF"`).
pub const NET_IFACE_SNAP_MAGIC: [u8; 4] = *b"RVIF";
/// Kernel net NAT snapshot magic (`rvisor-kernel-net`, `"RVNT"`).
pub const NET_NAT_SNAP_MAGIC: [u8; 4] = *b"RVNT";
/// Kernel net stack snapshot magic (`rvisor-kernel-net`, `"RVNS"`).
pub const NET_STACK_SNAPSHOT_MAGIC: [u8; 4] = *b"RVNS";
/// Kernel net TLS table full snapshot magic (`rvisor-kernel-net`, `"RVTF"`).
pub const NET_TLS_TABLE_FULL_MAGIC: [u8; 4] = *b"RVTF";
/// Kernel net TLS table compact snapshot magic (`rvisor-kernel-net`, `"RVTC"`).
pub const NET_TLS_TABLE_COMPACT_MAGIC: [u8; 4] = *b"RVTC";
/// Kernel net Unix socket snapshot magic (`rvisor-kernel-net`, `"RVUX"`).
pub const NET_UNIX_SNAP_MAGIC: [u8; 4] = *b"RVUX";

// ── Warden, platform, snapshot & GPU ─────────────────────────────────────────────────────────────

/// Live stub export payload magic (`rvisor-kernel-platform`, `"RVSE"`).
pub const LIVE_STUB_EXPORT_MAGIC: [u8; 4] = *b"RVSE";
/// Warden live stub handover inline metadata magic (`rvisor-warden`, `"RVLH"`).
pub const LIVE_STUB_HANDOVER_INLINE_MAGIC: [u8; 4] = *b"RVLH";
/// Warden snapshot manifest magic (`rvisor-warden-snapshot`, `"RVSM"`).
pub const SNAPSHOT_MANIFEST_MAGIC: [u8; 4] = *b"RVSM";
/// Warden snapshot extent tree magic (`rvisor-warden-snapshot`, `"RVWT"`).
pub const WARDEN_EXTENT_TREE_MAGIC: [u8; 4] = *b"RVWT";
/// Warden live-upgrade handover envelope magic (`rvisor-warden-snapshot`, `"RVHO"`).
pub const WARDEN_HANDOVER_MAGIC: [u8; 4] = *b"RVHO";
/// Warden snapshot table image index magic (`rvisor-warden-snapshot`, `"RVTI"`).
pub const TABLE_IMAGE_INDEX_MAGIC: [u8; 4] = *b"RVTI";
/// Warden live-migration manifest magic (`rvisor-warden-snapshot`, `"RVMG"`).
pub const MIGRATION_MANIFEST_MAGIC: [u8; 4] = *b"RVMG";
/// Warden live-migration wire frame magic (`rvisor-warden-snapshot`, `"RVMW"`).
pub const MIGRATION_WIRE_MAGIC: [u8; 4] = *b"RVMW";
/// Warden snapshot blob profile magic (`rvisor-warden-snapshot`, `"RVWP"`).
pub const WARDEN_BLOB_PROFILE_MAGIC: [u8; 4] = *b"RVWP";
/// Warden guestfs snapshot magic (`rvisor-warden-guestfs`, `"RVGF"`).
pub const GUESTFS_SNAPSHOT_MAGIC: [u8; 4] = *b"RVGF";
/// Warden network handover inline metadata magic (`rvisor-warden`, `"RVNW"`).
pub const NET_HANDOVER_INLINE_MAGIC: [u8; 4] = *b"RVNW";
/// Warden GPU handover inline metadata magic (`rvisor-warden`, `"RVGW"`).
pub const GPU_HANDOVER_INLINE_MAGIC: [u8; 4] = *b"RVGW";
/// Warden GPU extent tree magic (`rvisor-warden`, `"RVGE"`).
pub const GPU_EXTENT_TREE_MAGIC: [u8; 4] = *b"RVGE";
/// NVIDIA chardev handover magic (`rvisor-warden-gpu`, `"RVGH"`).
pub const NVIDIA_CHARDEV_HANDOVER_MAGIC: [u8; 4] = *b"RVGH";
/// GPU migration envelope magic (`rvisor-warden-gpu`, `"RVGM"`).
pub const GPU_MIGRATION_MAGIC: [u8; 4] = *b"RVGM";
/// GPU snapshot magic (`rvisor-warden-gpu`, `"RVGS"`).
pub const GPU_SNAPSHOT_MAGIC: [u8; 4] = *b"RVGS";
/// GPU I/O broker protocol magic (`rvisor-warden-gpuio`, `"RVGI"`).
pub const GPUIO_BROKER_MAGIC: [u8; 4] = *b"RVGI";
/// GPU I/O shared-memory ring header magic (`rvisor-warden-gpuio`, `"RVGR"`).
pub const GPUIO_RING_MAGIC: [u8; 4] = *b"RVGR";
/// GPU I/O checkpoint caller magic (`rvisor-warden-gpuio`, `"RVGC"`).
pub const GPUIO_CHECKPOINT_CALLER_MAGIC: [u8; 4] = *b"RVGC";

// ── Benchmarks & tooling ─────────────────────────────────────────────────────────────────────────

/// Cutover benchmark state file magic (`rvisor-bench`, `"RVCU"`).
pub const BENCH_CUTOVER_STATE_MAGIC: [u8; 4] = *b"RVCU";

/// Complete table of every registered 4-byte `RV*` magic constant in the workspace.
pub const ALL_MAGICS: &[(&str, [u8; 4])] = &[
    ("FRAME_MAGIC", FRAME_MAGIC),
    ("DATA_GRANT_MAGIC", DATA_GRANT_MAGIC),
    ("RVRP_MAGIC", RVRP_MAGIC),
    ("ENVELOPE_MAGIC", ENVELOPE_MAGIC),
    ("FRAMED_BLOB_MAGIC", FRAMED_BLOB_MAGIC),
    ("LEAF_MANIFEST_MAGIC", LEAF_MANIFEST_MAGIC),
    ("EXTENT_TREE_MAGIC", EXTENT_TREE_MAGIC),
    ("BLOB_SNAPSHOT_MANIFEST_MAGIC", BLOB_SNAPSHOT_MANIFEST_MAGIC),
    ("WARDEN_BUILD_MAGIC", WARDEN_BUILD_MAGIC),
    ("COLD_BOOT_SPEC_MAGIC", COLD_BOOT_SPEC_MAGIC),
    ("VIVID_SNAPSHOT_MAGIC", VIVID_SNAPSHOT_MAGIC),
    ("BUILD_INDEX_MAGIC", BUILD_INDEX_MAGIC),
    ("IMAGE_MAGIC", IMAGE_MAGIC),
    ("IMAGE_BUILD_RECEIPT_MAGIC", IMAGE_BUILD_RECEIPT_MAGIC),
    ("IMAGE_BUILD_SPEC_MAGIC", IMAGE_BUILD_SPEC_MAGIC),
    ("CONTROL_FRAME_MAGIC", CONTROL_FRAME_MAGIC),
    ("RAFT_FRAME_MAGIC", RAFT_FRAME_MAGIC),
    ("RAFT_CAP_PROBE_MAGIC", RAFT_CAP_PROBE_MAGIC),
    ("RAFT_WAL_MAGIC", RAFT_WAL_MAGIC),
    ("RAFT_SNAPSHOT_MAGIC", RAFT_SNAPSHOT_MAGIC),
    ("LOG_WAL_MAGIC", LOG_WAL_MAGIC),
    ("LOG_SNAPSHOT_MAGIC", LOG_SNAPSHOT_MAGIC),
    ("SHARD_SM_SNAP_MAGIC", SHARD_SM_SNAP_MAGIC),
    ("MEMBERSHIP_FRAME_MAGIC", MEMBERSHIP_FRAME_MAGIC),
    ("MEMBERSHIP_SNAPSHOT_MAGIC", MEMBERSHIP_SNAPSHOT_MAGIC),
    ("FUNCTION_ENTRY_MAGIC", FUNCTION_ENTRY_MAGIC),
    ("NET_POLICY_SPEC_MAGIC", NET_POLICY_SPEC_MAGIC),
    ("AUTOSCALER_PLUGIN_MAGIC", AUTOSCALER_PLUGIN_MAGIC),
    ("SCHEDULER_REPLAY_MAGIC", SCHEDULER_REPLAY_MAGIC),
    ("SCHEDULER_TRACE_MAGIC", SCHEDULER_TRACE_MAGIC),
    ("REGISTRY_FAMILY_STATE_MAGIC", REGISTRY_FAMILY_STATE_MAGIC),
    ("REGISTRY_STATE_MAGIC", REGISTRY_STATE_MAGIC),
    ("WORKER_JOURNAL_MAGIC", WORKER_JOURNAL_MAGIC),
    (
        "WORKER_HANDOVER_ENVELOPE_MAGIC",
        WORKER_HANDOVER_ENVELOPE_MAGIC,
    ),
    ("WORKER_HANDOVER_ACK_MAGIC", WORKER_HANDOVER_ACK_MAGIC),
    ("DATA_FRAME_MAGIC", DATA_FRAME_MAGIC),
    ("DATA_WAL_MAGIC", DATA_WAL_MAGIC),
    ("DATA_SNAPSHOT_MAGIC", DATA_SNAPSHOT_MAGIC),
    ("WARDEN_DATA_SNAPSHOT_MAGIC", WARDEN_DATA_SNAPSHOT_MAGIC),
    ("WORKER_DATA_MAGIC", WORKER_DATA_MAGIC),
    ("LEASE_COMMAND_MAGIC", LEASE_COMMAND_MAGIC),
    ("LEASE_SNAPSHOT_MAGIC", LEASE_SNAPSHOT_MAGIC),
    ("VOLUME_FRAME_MAGIC", VOLUME_FRAME_MAGIC),
    ("VOLUME_WAL_MAGIC", VOLUME_WAL_MAGIC),
    ("VOLUME_RAFT_SNAPSHOT_MAGIC", VOLUME_RAFT_SNAPSHOT_MAGIC),
    ("VOLUME_SNAPSHOT_MAGIC", VOLUME_SNAPSHOT_MAGIC),
    ("PAGER_PROTO_MAGIC", PAGER_PROTO_MAGIC),
    ("PAGER_PEER_STREAM_MAGIC", PAGER_PEER_STREAM_MAGIC),
    ("PAGER_PRESENCE_MAGIC", PAGER_PRESENCE_MAGIC),
    ("PAGER_BLOB_PROFILE_MAGIC", PAGER_BLOB_PROFILE_MAGIC),
    ("HOT_SET_HINT_MAGIC", HOT_SET_HINT_MAGIC),
    ("RING_MAGIC", RING_MAGIC),
    ("RING_HANDSHAKE_MAGIC", RING_HANDSHAKE_MAGIC),
    ("RING_FDPASS_HEAD_MAGIC", RING_FDPASS_HEAD_MAGIC),
    ("RING_FDPASS_CONT_MAGIC", RING_FDPASS_CONT_MAGIC),
    ("TUNNEL_MAGIC", TUNNEL_MAGIC),
    ("RAW_ATTACH_MAGIC", RAW_ATTACH_MAGIC),
    ("PORT_BLOCKS_SNAP_MAGIC", PORT_BLOCKS_SNAP_MAGIC),
    ("RVTN_KEY_ROTATION_MAGIC", RVTN_KEY_ROTATION_MAGIC),
    ("NIC_FRAME_MAGIC", NIC_FRAME_MAGIC),
    ("NIC_HELLO_MAGIC", NIC_HELLO_MAGIC),
    ("SWITCH_STATE_TOKEN_MAGIC", SWITCH_STATE_TOKEN_MAGIC),
    ("SHM_NIC_HANDOVER_MAGIC", SHM_NIC_HANDOVER_MAGIC),
    ("SWITCH_SHM_HANDOVER_MAGIC", SWITCH_SHM_HANDOVER_MAGIC),
    ("SWITCH_UPGRADE_MAGIC", SWITCH_UPGRADE_MAGIC),
    ("NET_IFACE_SNAP_MAGIC", NET_IFACE_SNAP_MAGIC),
    ("NET_NAT_SNAP_MAGIC", NET_NAT_SNAP_MAGIC),
    ("NET_STACK_SNAPSHOT_MAGIC", NET_STACK_SNAPSHOT_MAGIC),
    ("NET_TLS_TABLE_FULL_MAGIC", NET_TLS_TABLE_FULL_MAGIC),
    ("NET_TLS_TABLE_COMPACT_MAGIC", NET_TLS_TABLE_COMPACT_MAGIC),
    ("NET_UNIX_SNAP_MAGIC", NET_UNIX_SNAP_MAGIC),
    ("LIVE_STUB_EXPORT_MAGIC", LIVE_STUB_EXPORT_MAGIC),
    (
        "LIVE_STUB_HANDOVER_INLINE_MAGIC",
        LIVE_STUB_HANDOVER_INLINE_MAGIC,
    ),
    ("SNAPSHOT_MANIFEST_MAGIC", SNAPSHOT_MANIFEST_MAGIC),
    ("WARDEN_EXTENT_TREE_MAGIC", WARDEN_EXTENT_TREE_MAGIC),
    ("WARDEN_HANDOVER_MAGIC", WARDEN_HANDOVER_MAGIC),
    ("TABLE_IMAGE_INDEX_MAGIC", TABLE_IMAGE_INDEX_MAGIC),
    ("MIGRATION_MANIFEST_MAGIC", MIGRATION_MANIFEST_MAGIC),
    ("MIGRATION_WIRE_MAGIC", MIGRATION_WIRE_MAGIC),
    ("WARDEN_BLOB_PROFILE_MAGIC", WARDEN_BLOB_PROFILE_MAGIC),
    ("GUESTFS_SNAPSHOT_MAGIC", GUESTFS_SNAPSHOT_MAGIC),
    ("NET_HANDOVER_INLINE_MAGIC", NET_HANDOVER_INLINE_MAGIC),
    ("GPU_HANDOVER_INLINE_MAGIC", GPU_HANDOVER_INLINE_MAGIC),
    ("GPU_EXTENT_TREE_MAGIC", GPU_EXTENT_TREE_MAGIC),
    (
        "NVIDIA_CHARDEV_HANDOVER_MAGIC",
        NVIDIA_CHARDEV_HANDOVER_MAGIC,
    ),
    ("GPU_MIGRATION_MAGIC", GPU_MIGRATION_MAGIC),
    ("GPU_SNAPSHOT_MAGIC", GPU_SNAPSHOT_MAGIC),
    ("GPUIO_BROKER_MAGIC", GPUIO_BROKER_MAGIC),
    ("GPUIO_RING_MAGIC", GPUIO_RING_MAGIC),
    (
        "GPUIO_CHECKPOINT_CALLER_MAGIC",
        GPUIO_CHECKPOINT_CALLER_MAGIC,
    ),
    ("BENCH_CUTOVER_STATE_MAGIC", BENCH_CUTOVER_STATE_MAGIC),
];

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn all_registered_magics_are_unique_and_rv_prefixed() {
        let mut seen: HashMap<[u8; 4], &str> = HashMap::new();
        for &(name, magic) in ALL_MAGICS {
            assert_eq!(
                &magic[0..2],
                b"RV",
                "magic {name} ({magic:?}) does not start with RV"
            );
            assert!(
                magic
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
                "magic {name} ({magic:?}) must be uppercase ASCII alphanumeric"
            );
            if let Some(prev) = seen.insert(magic, name) {
                panic!(
                    "duplicate 4-byte magic {:?}: {prev} and {name}",
                    std::str::from_utf8(&magic).unwrap_or("????")
                );
            }
        }
    }
}
