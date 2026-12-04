use std::collections::BTreeMap;

use super::*;
use crate::object_tree::RmObjectTreeSnapshot;
use crate::passthrough::{BrokerFdId, CapabilityMask, GuestFd, PassthroughFd, VirtualDeviceKind};
use crate::pinned::PinnedExtentSnapshot;

fn sample_proxy_state(guest_fds: &[u32]) -> NvidiaUpgradeState {
    let open_fds = guest_fds
        .iter()
        .enumerate()
        .map(|(idx, &gfd)| PassthroughFd {
            guest_fd: GuestFd(gfd),
            broker_fd: BrokerFdId((idx as u32) + 10),
            device_kind: VirtualDeviceKind::NvidiaCtl,
            virtual_minor: NVIDIA_CTL_MINOR,
            open_flags: 2,
            capabilities: CapabilityMask::DEFAULT_COMPUTE,
            non_savable: false,
            uvm_mappings_untracked: false,
        })
        .collect();
    NvidiaUpgradeState {
        assigned_gpus: Vec::new(),
        capabilities: CapabilityMask::DEFAULT_COMPUTE,
        driver_abi: None,
        open_fds,
        object_tree: RmObjectTreeSnapshot::default(),
        uvm_initialized_with_sharing: false,
        uvm_sharing_added: Vec::new(),
        dev_dir: "/dev".to_string(),
        device_instances: BTreeMap::new(),
        mmap_contexts: BTreeMap::new(),
        client_fds: BTreeMap::new(),
        pinned_extents: PinnedExtentSnapshot::default(),
        os_desc_pins: Vec::new(),
    }
}

fn raw_frame(lease_fds: &[u32], proxy_bytes: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_MAGIC);
    buf.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_VERSION.to_le_bytes());
    buf.extend_from_slice(&(lease_fds.len() as u32).to_le_bytes());
    for &fd in lease_fds {
        buf.extend_from_slice(&fd.to_le_bytes());
    }
    buf.extend_from_slice(&(proxy_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(proxy_bytes);
    buf
}

#[test]
fn codec_roundtrip_empty_and_populated_leases() {
    let empty = NvidiaChardevHandoverState {
        proxy_state: sample_proxy_state(&[]),
        open_lease_fds: vec![],
    };
    let bytes = empty.encode().expect("encode empty");
    let decoded = NvidiaChardevHandoverState::decode(&bytes).expect("decode empty");
    assert_eq!(decoded, empty);

    let populated = NvidiaChardevHandoverState {
        proxy_state: sample_proxy_state(&[1, 3, 7]),
        open_lease_fds: vec![1, 3, 7],
    };
    let bytes = populated.encode().expect("encode populated");
    let decoded = NvidiaChardevHandoverState::decode(&bytes).expect("decode populated");
    assert_eq!(decoded, populated);

    // Subset of proxy open_fds is also valid (e.g. proxy-only internal fd).
    let subset = NvidiaChardevHandoverState {
        proxy_state: sample_proxy_state(&[1, 3, 7]),
        open_lease_fds: vec![1, 7],
    };
    let bytes = subset.encode().expect("encode subset");
    let decoded = NvidiaChardevHandoverState::decode(&bytes).expect("decode subset");
    assert_eq!(decoded, subset);
}

#[test]
fn codec_rejects_corrupt_magic_bad_version_and_trailing_bytes() {
    let state = NvidiaChardevHandoverState {
        proxy_state: sample_proxy_state(&[1, 2]),
        open_lease_fds: vec![1, 2],
    };
    let wire = state.encode().unwrap();

    assert!(NvidiaChardevHandoverState::decode(&[]).is_err());
    assert!(NvidiaChardevHandoverState::decode(&wire[..3]).is_err());

    let mut bad_magic = wire.clone();
    bad_magic[0] ^= 0xFF;
    assert!(NvidiaChardevHandoverState::decode(&bad_magic).is_err());

    let mut bad_ver = wire.clone();
    bad_ver[4..6].copy_from_slice(&(NVIDIA_CHARDEV_HANDOVER_VERSION + 1).to_le_bytes());
    assert!(NvidiaChardevHandoverState::decode(&bad_ver).is_err());

    let mut trailing = wire.clone();
    trailing.push(0x42);
    assert!(NvidiaChardevHandoverState::decode(&trailing).is_err());

    assert!(NvidiaChardevHandoverState::decode(&wire[..wire.len() - 1]).is_err());
}

#[test]
fn codec_rejects_unsorted_duplicate_and_unknown_lease_fds() {
    let proxy_state = sample_proxy_state(&[1, 2, 5]);
    let proxy_bytes = proxy_state.encode().unwrap();

    // Unsorted
    let unsorted = NvidiaChardevHandoverState {
        proxy_state: proxy_state.clone(),
        open_lease_fds: vec![5, 2],
    };
    assert!(unsorted.encode().is_err());
    let wire = raw_frame(&[5, 2], &proxy_bytes);
    assert!(NvidiaChardevHandoverState::decode(&wire).is_err());

    // Duplicate
    let duplicate = NvidiaChardevHandoverState {
        proxy_state: proxy_state.clone(),
        open_lease_fds: vec![2, 2],
    };
    assert!(duplicate.encode().is_err());
    let wire = raw_frame(&[2, 2], &proxy_bytes);
    assert!(NvidiaChardevHandoverState::decode(&wire).is_err());

    // Unknown fd not in proxy_state.open_fds
    let unknown = NvidiaChardevHandoverState {
        proxy_state,
        open_lease_fds: vec![1, 99],
    };
    assert!(unknown.encode().is_err());
    let wire = raw_frame(&[1, 99], &proxy_bytes);
    assert!(NvidiaChardevHandoverState::decode(&wire).is_err());
}

#[test]
fn codec_rejects_oversized_counts_without_oom() {
    let mut huge_leases = Vec::new();
    huge_leases.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_MAGIC);
    huge_leases.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_VERSION.to_le_bytes());
    huge_leases.extend_from_slice(&((MAX_CHARDEV_HANDOVER_LEASE_FDS as u32) + 1).to_le_bytes());
    assert!(NvidiaChardevHandoverState::decode(&huge_leases).is_err());

    let mut oom_leases = Vec::new();
    oom_leases.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_MAGIC);
    oom_leases.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_VERSION.to_le_bytes());
    oom_leases.extend_from_slice(&10_000u32.to_le_bytes());
    assert!(NvidiaChardevHandoverState::decode(&oom_leases).is_err());

    let mut huge_proxy = Vec::new();
    huge_proxy.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_MAGIC);
    huge_proxy.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_VERSION.to_le_bytes());
    huge_proxy.extend_from_slice(&0u32.to_le_bytes());
    huge_proxy
        .extend_from_slice(&((MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES as u32) + 1).to_le_bytes());
    assert!(NvidiaChardevHandoverState::decode(&huge_proxy).is_err());
}
