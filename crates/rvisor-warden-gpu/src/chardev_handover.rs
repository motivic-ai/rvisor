//! Live blue-green warden handover codec and standby installer for
//! [`NvidiaDeviceFile`].
//!
//! Wraps [`NvidiaUpgradeState`] with the sorted set of open VFS file-description
//! [`GuestFd`] leases held by [`NvidiaDeviceFile`] so standby Warden B can
//! reconstruct both the [`NvidiaProxy`] and its VFS [`FileOps`] lease table
//! without closing broker descriptors or disrupting guest CUDA workloads.

use std::collections::BTreeSet;
use std::sync::Arc;

use rvisor_kernel_fs::{FileOps, Filesystem, Vfs, makedev};
use rvisor_kernel_table::RegisteredThread;

use crate::chardev::{
    DeviceRegistry, NODE_CTL, NODE_UVM, NVIDIA_CTL_MINOR, NVIDIA_FILE_KIND, NVIDIA_MAJOR,
    NVIDIA_UVM_MAJOR, NvidiaDeviceFile, add_node, spawn_poll_waker,
};
use crate::nvidia::{NvidiaProxy, NvidiaUpgradeState};
use crate::passthrough::{BrokerRole, BrokerTransport, GuestPin, PassthroughError};
use crate::pinned::PinnedExtent;

/// Magic header for serialized [`NvidiaChardevHandoverState`] payloads.
pub const NVIDIA_CHARDEV_HANDOVER_MAGIC: [u8; 4] = *b"RVGH";
/// Current wire format version for [`NvidiaChardevHandoverState`].
pub const NVIDIA_CHARDEV_HANDOVER_VERSION: u16 = 1;
/// Upper bound on open VFS lease descriptors in a single handover payload.
pub const MAX_CHARDEV_HANDOVER_LEASE_FDS: usize = 65_536;
/// Upper bound on the embedded [`NvidiaUpgradeState`] byte length (64 MiB).
pub const MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES: usize = 64 * 1024 * 1024;

/// Versioned blue-green handover snapshot for [`NvidiaDeviceFile`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NvidiaChardevHandoverState {
    /// Complete [`NvidiaProxy`] state snapshot.
    pub proxy_state: NvidiaUpgradeState,
    /// Strictly sorted, deduplicated [`GuestFd`](crate::passthrough::GuestFd)
    /// ids representing open VFS file descriptions that still hold an `FdLease`.
    pub open_lease_fds: Vec<u32>,
}

impl NvidiaChardevHandoverState {
    /// Validates all structural and cross-table invariants:
    /// - `open_lease_fds.len() <= MAX_CHARDEV_HANDOVER_LEASE_FDS`
    /// - `open_lease_fds` is strictly ascending (sorted and unique)
    /// - every `fd` in `open_lease_fds` exists in `proxy_state.open_fds`
    pub fn validate(&self) -> Result<(), PassthroughError> {
        if self.open_lease_fds.len() > MAX_CHARDEV_HANDOVER_LEASE_FDS {
            return Err(invalid_handover(format!(
                "open_lease_fds count {} exceeds limit {MAX_CHARDEV_HANDOVER_LEASE_FDS}",
                self.open_lease_fds.len()
            )));
        }
        for pair in self.open_lease_fds.windows(2) {
            if pair[0] >= pair[1] {
                return Err(invalid_handover(format!(
                    "open_lease_fds must be strictly sorted and unique (found {} followed by {})",
                    pair[0], pair[1]
                )));
            }
        }
        let open_proxy_fds: BTreeSet<u32> = self
            .proxy_state
            .open_fds
            .iter()
            .map(|f| f.guest_fd.0)
            .collect();
        for &fd in &self.open_lease_fds {
            if !open_proxy_fds.contains(&fd) {
                return Err(invalid_handover(format!(
                    "open_lease_fds references unknown guest_fd {fd} not present in proxy_state.open_fds"
                )));
            }
        }
        Ok(())
    }

    /// Encodes this handover state into a deterministic, versioned binary frame.
    pub fn encode(&self) -> Result<Vec<u8>, PassthroughError> {
        self.validate()?;
        let proxy_bytes = self.proxy_state.encode()?;
        if proxy_bytes.len() > MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES {
            return Err(invalid_handover(format!(
                "encoded proxy_state length {} exceeds limit {MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES}",
                proxy_bytes.len()
            )));
        }
        let lease_count = u32::try_from(self.open_lease_fds.len())
            .map_err(|_| invalid_handover("open_lease_fds count overflows u32"))?;
        let proxy_len = u32::try_from(proxy_bytes.len())
            .map_err(|_| invalid_handover("proxy_state byte length overflows u32"))?;

        let total_len = 4 + 2 + 4 + self.open_lease_fds.len() * 4 + 4 + proxy_bytes.len();
        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_MAGIC);
        buf.extend_from_slice(&NVIDIA_CHARDEV_HANDOVER_VERSION.to_le_bytes());
        buf.extend_from_slice(&lease_count.to_le_bytes());
        for &fd in &self.open_lease_fds {
            buf.extend_from_slice(&fd.to_le_bytes());
        }
        buf.extend_from_slice(&proxy_len.to_le_bytes());
        buf.extend_from_slice(&proxy_bytes);
        Ok(buf)
    }

    /// Decodes and strictly validates a binary frame produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, PassthroughError> {
        let mut cursor = bytes;

        let magic = take_fixed::<4>(&mut cursor, "magic")?;
        if magic != NVIDIA_CHARDEV_HANDOVER_MAGIC {
            return Err(invalid_handover("invalid chardev handover magic"));
        }

        let version = u16::from_le_bytes(take_fixed::<2>(&mut cursor, "version")?);
        if version != NVIDIA_CHARDEV_HANDOVER_VERSION {
            return Err(invalid_handover(format!(
                "unsupported chardev handover wire version {version}"
            )));
        }

        let lease_count =
            u32::from_le_bytes(take_fixed::<4>(&mut cursor, "open_lease_fds len")?) as usize;
        if lease_count > MAX_CHARDEV_HANDOVER_LEASE_FDS {
            return Err(invalid_handover(format!(
                "open_lease_fds count {lease_count} exceeds limit {MAX_CHARDEV_HANDOVER_LEASE_FDS}"
            )));
        }
        let lease_bytes = lease_count
            .checked_mul(4)
            .ok_or_else(|| invalid_handover("open_lease_fds byte length overflow"))?;
        if lease_bytes > cursor.len() {
            return Err(invalid_handover(format!(
                "open_lease_fds count {lease_count} requires {lease_bytes} bytes, only {} remaining",
                cursor.len()
            )));
        }
        let mut open_lease_fds = Vec::with_capacity(lease_count);
        for _ in 0..lease_count {
            let fd = u32::from_le_bytes(take_fixed::<4>(&mut cursor, "open_lease_fd")?);
            open_lease_fds.push(fd);
        }

        let proxy_len =
            u32::from_le_bytes(take_fixed::<4>(&mut cursor, "proxy_state len")?) as usize;
        if proxy_len > MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES {
            return Err(invalid_handover(format!(
                "proxy_state length {proxy_len} exceeds limit {MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES}"
            )));
        }
        if proxy_len > cursor.len() {
            return Err(invalid_handover(format!(
                "proxy_state length {proxy_len} exceeds {} remaining bytes",
                cursor.len()
            )));
        }
        let (proxy_bytes, rest) = cursor.split_at(proxy_len);
        if !rest.is_empty() {
            return Err(invalid_handover(format!(
                "trailing {} byte(s) in chardev handover state",
                rest.len()
            )));
        }

        let proxy_state = NvidiaUpgradeState::decode(proxy_bytes)?;
        let state = Self {
            proxy_state,
            open_lease_fds,
        };
        state.validate()?;
        Ok(state)
    }
}

/// Installs an [`NvidiaDeviceFile`] on standby Warden B from a handed-over
/// [`NvidiaChardevHandoverState`].
///
/// - Validates `state` and reconstructs [`NvidiaProxy`] in [`BrokerRole::Standby`]
///   via [`NvidiaProxy::from_upgrade_state_with_pins`].
/// - Starts the poll waker thread if the broker transport provides a poll notifier.
/// - When `dev` is `Some(dev)`, creates `nvidiactl`, `nvidia-uvm`, and `nvidia0..N`
///   in `dev`, rolling back any created entries if a later node or VFS registration
///   fails. When `dev` is `None`, assumes the restored `Vfs` already carries those
///   devfs inodes and only registers [`NVIDIA_FILE_KIND`] via
///   [`Vfs::try_register_file_ops`].
/// - Pre-populates `leases` with one `FdLease` per fd in `state.open_lease_fds`.
pub fn install_nvidia_devices_from_handover<B, F>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: Option<&Filesystem>,
    transport: B,
    state: NvidiaChardevHandoverState,
    registry: Option<Arc<dyn DeviceRegistry>>,
    pin_rebind: F,
) -> Result<Arc<NvidiaDeviceFile<B>>, String>
where
    B: BrokerTransport + 'static,
    F: FnMut(&PinnedExtent) -> Result<GuestPin, PassthroughError>,
{
    state
        .validate()
        .map_err(|e| format!("invalid chardev handover state: {e}"))?;

    let NvidiaChardevHandoverState {
        proxy_state,
        open_lease_fds,
    } = state;

    let proxy = Arc::new(
        NvidiaProxy::from_upgrade_state_with_pins(
            transport,
            proxy_state,
            BrokerRole::Standby,
            pin_rebind,
        )
        .map_err(|e| format!("restore NvidiaProxy from handover state: {e}"))?,
    );

    let notifier = proxy
        .passthrough()
        .broker()
        .poll_notifier()
        .map_err(|e| format!("acquire broker poll notifier: {e}"))?;
    let waiters = notifier
        .map(spawn_poll_waker)
        .transpose()
        .map_err(|e| format!("spawn gpu-poll-wake thread: {e}"))?;

    let gpus = proxy.assigned_gpus().len() as u32;
    let mut created_nodes: Vec<Vec<u8>> = Vec::new();
    if let Some(dev_fs) = dev {
        let mut nodes: Vec<(Vec<u8>, u64, u64)> = Vec::with_capacity(2 + gpus as usize);
        nodes.push((
            b"nvidiactl".to_vec(),
            makedev(NVIDIA_MAJOR, NVIDIA_CTL_MINOR),
            NODE_CTL,
        ));
        nodes.push((
            b"nvidia-uvm".to_vec(),
            makedev(NVIDIA_UVM_MAJOR, 0),
            NODE_UVM,
        ));
        for minor in 0..gpus {
            nodes.push((
                format!("nvidia{minor}").into_bytes(),
                makedev(NVIDIA_MAJOR, minor),
                u64::from(minor),
            ));
        }
        for (name, rdev, tag) in nodes {
            if let Err(errno) = add_node(thread, dev_fs, &name, rdev, NVIDIA_FILE_KIND, tag) {
                rollback_dev_nodes(thread, dev_fs, &created_nodes);
                return Err(format!(
                    "create devfs node '{}': errno {}",
                    String::from_utf8_lossy(&name),
                    errno.0
                ));
            }
            created_nodes.push(name);
        }
    }

    let file = Arc::new(NvidiaDeviceFile::from_handover_parts(
        proxy,
        waiters,
        registry,
        &open_lease_fds,
    ));

    if let Err(errno) =
        vfs.try_register_file_ops(NVIDIA_FILE_KIND, Arc::clone(&file) as Arc<dyn FileOps>)
    {
        if let Some(dev_fs) = dev {
            rollback_dev_nodes(thread, dev_fs, &created_nodes);
        }
        // Prevent FdLease::drop from issuing close_fd on failed standby install.
        file.mark_handed_over();
        return Err(format!(
            "register NVIDIA_FILE_KIND in Vfs: errno {}",
            errno.0
        ));
    }

    Ok(file)
}

fn rollback_dev_nodes(thread: &RegisteredThread, dev: &Filesystem, names: &[Vec<u8>]) {
    for name in names.iter().rev() {
        let _ = dev.unlink(thread, dev.root_dentry(), name);
    }
}

fn take_fixed<const N: usize>(
    cursor: &mut &[u8],
    field: &str,
) -> Result<[u8; N], PassthroughError> {
    if cursor.len() < N {
        return Err(invalid_handover(format!(
            "unexpected EOF reading {field}: need {N} bytes, {} remaining",
            cursor.len()
        )));
    }
    let (head, tail) = cursor.split_at(N);
    *cursor = tail;
    let mut out = [0u8; N];
    out.copy_from_slice(head);
    Ok(out)
}

fn invalid_handover(msg: impl Into<String>) -> PassthroughError {
    PassthroughError::InvalidArgument(msg.into())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::object_tree::RmObjectTreeSnapshot;
    use crate::passthrough::{
        BrokerFdId, CapabilityMask, GuestFd, PassthroughFd, VirtualDeviceKind,
    };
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
        huge_proxy.extend_from_slice(
            &((MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES as u32) + 1).to_le_bytes(),
        );
        assert!(NvidiaChardevHandoverState::decode(&huge_proxy).is_err());
    }
}
