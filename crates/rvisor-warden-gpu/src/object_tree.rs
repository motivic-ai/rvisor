//! Arena-backed NVIDIA RM object dependency tree.
//!
//! Tracks NVIDIA Resource Manager clients (`RootClient`) and child objects
//! using generational handles (`RmSlotHandle`) stored in a flat arena with zero
//! reference-counted cycles. Supports both parent/child hierarchy edges and
//! arbitrary cross-object dependency edges (`deps` / `rdeps`), recursive cascade
//! teardown with deferred lock-free cleanup actions, exact GPU VRAM accounting,
//! and pre-checkpoint audit classification.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use crate::passthrough::{BrokerFdId, GuestFd};
use crate::pinned::PinId;

/// NVIDIA RM client handle (`hClient`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct RmClientHandle(pub u32);

/// NVIDIA RM object handle (`hObject`, unique within a client).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct RmObjectHandle(pub u32);

/// Generational arena handle for an [`RmObjectNode`].
///
/// Live slots carry odd generations (`1, 3, 5, ...`); retired slots advance to
/// even generations so stale handles resolve to `None`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct RmSlotHandle {
    pub index: u32,
    pub generation: u32,
}

impl RmSlotHandle {
    /// Returns `true` if the generation parity marks a live handle.
    pub const fn is_live_parity(self) -> bool {
        self.generation & 1 == 1
    }
}

/// Classification of tracked NVIDIA RM objects for VRAM accounting and
/// pre-checkpoint eligibility auditing.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RmObjectKind {
    /// Root RM client allocated via `NV01_ROOT_CLIENT`.
    RootClient,
    /// Virtualized GPU device object (`NV01_DEVICE_0`).
    Device { virtual_gpu_index: u32 },
    /// Virtualized GPU subdevice object (`NV20_SUBDEVICE_0`).
    SubDevice { virtual_gpu_index: u32 },
    /// Checkpointable CUDA compute channel / context.
    ComputeContext,
    /// Checkpointable GPU device VRAM allocation (counted in snapshot headroom).
    DeviceMemory { bytes: u64 },
    /// Host guest pages pinned by the driver for DMA (linked to [`PinId`]).
    HostPinnedMemory { pin_id: PinId },
    /// Unified Virtual Memory allocation (blocks GPU checkpoint).
    UvmAllocation { bytes: u64 },
    /// 3D / graphics context (blocks GPU checkpoint).
    GraphicsContext,
    /// Hardware video encode/decode context (blocks GPU checkpoint).
    VideoContext,
    /// MIG GPU/Compute instance subscription (blocks GPU checkpoint).
    MigPartitionRef { gi_id: u32, ci_id: u32 },
    /// Internode Memory Exchange session (blocks GPU checkpoint).
    ImexSession,
    /// Cross-process / shareable export handle (blocks GPU checkpoint).
    ShareableExportHandle,
    /// NVLink / fabric multicast object (blocks GPU checkpoint).
    MulticastObject,
    /// OS event descriptor associated with an RM object.
    EventOsDescriptor { broker_fd: BrokerFdId },
    /// Any other tracked RM object class that cannot be safely restored.
    MiscNonRestorable { class_id: u32 },
}

impl RmObjectKind {
    /// Return GPU device VRAM bytes attributed to this object for checkpoint headroom.
    pub const fn device_vram_bytes(self) -> u64 {
        match self {
            Self::DeviceMemory { bytes } => bytes,
            _ => 0,
        }
    }

    /// Return UVM bytes attributed to this object.
    pub const fn uvm_bytes(self) -> u64 {
        match self {
            Self::UvmAllocation { bytes } => bytes,
            _ => 0,
        }
    }

    /// If this object kind blocks GPU checkpointing, return the structured reason.
    pub const fn non_checkpointable_reason(
        self,
        client: RmClientHandle,
        object: RmObjectHandle,
    ) -> Option<NonCheckpointableReason> {
        match self {
            Self::UvmAllocation { bytes } => Some(NonCheckpointableReason::UvmAllocation {
                client,
                object,
                bytes,
            }),
            Self::GraphicsContext => {
                Some(NonCheckpointableReason::GraphicsContext { client, object })
            }
            Self::VideoContext => Some(NonCheckpointableReason::VideoContext { client, object }),
            Self::MigPartitionRef { gi_id, ci_id } => {
                Some(NonCheckpointableReason::MigPartitionRef {
                    client,
                    object,
                    gi_id,
                    ci_id,
                })
            }
            Self::ImexSession => Some(NonCheckpointableReason::ImexSession { client, object }),
            Self::ShareableExportHandle => {
                Some(NonCheckpointableReason::ShareableExportHandle { client, object })
            }
            Self::MulticastObject => {
                Some(NonCheckpointableReason::MulticastObject { client, object })
            }
            Self::MiscNonRestorable { class_id } => {
                Some(NonCheckpointableReason::MiscNonRestorable {
                    client,
                    object,
                    class_id,
                })
            }
            Self::RootClient
            | Self::Device { .. }
            | Self::SubDevice { .. }
            | Self::ComputeContext
            | Self::DeviceMemory { .. }
            | Self::HostPinnedMemory { .. }
            | Self::EventOsDescriptor { .. } => None,
        }
    }
}

/// Structured reason explaining why a GPU sandbox cannot be checkpointed.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum NonCheckpointableReason {
    UvmAllocation {
        client: RmClientHandle,
        object: RmObjectHandle,
        bytes: u64,
    },
    GraphicsContext {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    VideoContext {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    MigPartitionRef {
        client: RmClientHandle,
        object: RmObjectHandle,
        gi_id: u32,
        ci_id: u32,
    },
    ImexSession {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    ShareableExportHandle {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    MulticastObject {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    MiscNonRestorable {
        client: RmClientHandle,
        object: RmObjectHandle,
        class_id: u32,
    },
    /// Sandbox is assigned a MIG slice (CUDA checkpoint unsupported on MIG).
    MigSliceAssigned {
        virtual_gpu_index: u32,
        gi_id: u32,
        ci_id: u32,
    },
    /// Sandbox holds an open non-savable device file descriptor.
    NonSavableDeviceFd { guest_fd: GuestFd },
    /// `/dev/nvidia-uvm` descriptor has mappings outside the single 2 MiB plain-CUDA shape.
    UvmMappings {
        guest_fd: GuestFd,
        count: usize,
        bytes: u64,
    },
    /// `/dev/nvidia-uvm` descriptor had mappings before a warden upgrade whose holds were not
    /// transferred; close the descriptor before checkpointing.
    UvmMappingsUntrackedAfterUpgrade { guest_fd: GuestFd },
}

impl fmt::Display for NonCheckpointableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UvmAllocation {
                client,
                object,
                bytes,
            } => write!(
                f,
                "unified memory (UVM) allocation ({bytes} bytes) on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::GraphicsContext { client, object } => write!(
                f,
                "graphics context on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::VideoContext { client, object } => write!(
                f,
                "video context on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::MigPartitionRef {
                client,
                object,
                gi_id,
                ci_id,
            } => write!(
                f,
                "MIG partition ref (GI {gi_id}/CI {ci_id}) on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::ImexSession { client, object } => write!(
                f,
                "IMEX session on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::ShareableExportHandle { client, object } => write!(
                f,
                "shareable export handle on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::MulticastObject { client, object } => write!(
                f,
                "multicast object on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::MiscNonRestorable {
                client,
                object,
                class_id,
            } => write!(
                f,
                "non-restorable RM class 0x{class_id:x} on client 0x{:x} object 0x{:x}",
                client.0, object.0
            ),
            Self::MigSliceAssigned {
                virtual_gpu_index,
                gi_id,
                ci_id,
            } => write!(
                f,
                "virtual GPU {virtual_gpu_index} is a MIG slice (GI {gi_id}/CI {ci_id})"
            ),
            Self::NonSavableDeviceFd { guest_fd } => {
                write!(f, "non-savable device fd {} is open", guest_fd.0)
            }
            Self::UvmMappings {
                guest_fd,
                count,
                bytes,
            } => write!(
                f,
                "UVM descriptor {} has {count} {}, {bytes} bytes",
                guest_fd.0,
                if *count == 1 { "mapping" } else { "mappings" }
            ),
            Self::UvmMappingsUntrackedAfterUpgrade { guest_fd } => write!(
                f,
                "UVM descriptor {} had mappings before warden upgrade; close it before checkpointing",
                guest_fd.0
            ),
        }
    }
}

/// Deferred host/tracker cleanup action emitted during cascade teardown so the
/// caller can execute it outside the object tree lock without lock inversion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeferredCleanup {
    UnpinHostMemory {
        pin_id: PinId,
    },
    CloseEventDescriptor {
        broker_fd: BrokerFdId,
    },
    ReleaseExportHandle {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    ReleaseDeviceMemory {
        client: RmClientHandle,
        object: RmObjectHandle,
        bytes: u64,
    },
    ReleaseUvmAllocation {
        client: RmClientHandle,
        object: RmObjectHandle,
        bytes: u64,
    },
}

/// Result of freeing an RM object or root client, including all cascade-freed
/// dependents, reclaimed VRAM accounting, and deferred cleanup actions.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CascadeFreeReport {
    pub freed_objects: Vec<(RmClientHandle, RmObjectHandle)>,
    pub reclaimed_device_vram_bytes: u64,
    pub reclaimed_uvm_bytes: u64,
    pub deferred_cleanups: Vec<DeferredCleanup>,
}

/// Errors returned by [`RmObjectTree`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObjectTreeError {
    DuplicateClient(RmClientHandle),
    UnknownClient(RmClientHandle),
    DuplicateObject {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    UnknownObject {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    UnknownParent {
        client: RmClientHandle,
        parent: RmObjectHandle,
    },
    SelfDependency {
        client: RmClientHandle,
        object: RmObjectHandle,
    },
    InvalidRootKind,
    /// Allocation would overflow 64-bit VRAM or UVM byte accounting.
    AccountingOverflow,
}

impl fmt::Display for ObjectTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateClient(c) => write!(f, "RM client 0x{:x} already exists", c.0),
            Self::UnknownClient(c) => write!(f, "unknown RM client 0x{:x}", c.0),
            Self::DuplicateObject { client, object } => write!(
                f,
                "RM object (0x{:x}, 0x{:x}) already exists",
                client.0, object.0
            ),
            Self::UnknownObject { client, object } => {
                write!(f, "unknown RM object (0x{:x}, 0x{:x})", client.0, object.0)
            }
            Self::UnknownParent { client, parent } => {
                write!(f, "unknown RM parent (0x{:x}, 0x{:x})", client.0, parent.0)
            }
            Self::SelfDependency { client, object } => write!(
                f,
                "RM object (0x{:x}, 0x{:x}) cannot depend on itself",
                client.0, object.0
            ),
            Self::InvalidRootKind => {
                write!(f, "RootClient objects must be created via create_client")
            }
            Self::AccountingOverflow => {
                write!(f, "GPU memory accounting overflow")
            }
        }
    }
}

impl std::error::Error for ObjectTreeError {}

/// Single live node stored inside the [`RmObjectTree`] arena.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RmObjectNode {
    pub handle: RmSlotHandle,
    pub client: RmClientHandle,
    pub object: RmObjectHandle,
    pub parent: Option<RmSlotHandle>,
    pub kind: RmObjectKind,
    /// Objects this node depends on (including `parent` if present).
    pub deps: BTreeSet<RmSlotHandle>,
    /// Reverse dependencies: objects that depend on this node and MUST be
    /// cascade-freed when this node is freed.
    pub rdeps: BTreeSet<RmSlotHandle>,
}

#[derive(Clone, Debug)]
struct ArenaSlot {
    generation: u32,
    node: Option<RmObjectNode>,
}

/// Serializable plain-data record representing one object in a snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RmObjectSnapshotEntry {
    pub client: RmClientHandle,
    pub object: RmObjectHandle,
    pub parent: Option<RmObjectHandle>,
    pub kind: RmObjectKind,
    pub extra_deps: Vec<(RmClientHandle, RmObjectHandle)>,
}

/// Plain-data snapshot of [`RmObjectTree`] suitable for embedding in [`crate::snapshot::GpuSnapshotImage`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RmObjectTreeSnapshot {
    pub entries: Vec<RmObjectSnapshotEntry>,
    pub total_device_vram_bytes: u64,
    pub total_uvm_bytes: u64,
}

/// Arena-backed dependency graph of NVIDIA RM clients and objects.
#[derive(Clone, Debug, Default)]
pub struct RmObjectTree {
    slots: Vec<ArenaSlot>,
    free_list: Vec<u32>,
    by_rm_id: BTreeMap<(RmClientHandle, RmObjectHandle), RmSlotHandle>,
    client_vram: BTreeMap<RmClientHandle, u64>,
    client_uvm: BTreeMap<RmClientHandle, u64>,
    total_device_vram_bytes: u64,
    total_uvm_bytes: u64,
    live_count: usize,
}

impl RmObjectTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently live RM objects (including root clients).
    pub const fn live_count(&self) -> usize {
        self.live_count
    }

    /// Returns `true` if any live RM client, context, or memory object exists in the tree.
    pub const fn has_active_cuda_context(&self) -> bool {
        self.live_count > 0
    }

    /// Counts `(rm_clients, rm_contexts, rm_non_root_objects)` currently live in the tree.
    pub fn active_rm_counts(&self) -> (usize, usize, usize) {
        let mut clients = 0usize;
        let mut contexts = 0usize;
        let mut non_root = 0usize;
        for slot in &self.slots {
            let Some(node) = slot.node.as_ref() else {
                continue;
            };
            match &node.kind {
                RmObjectKind::RootClient => clients += 1,
                RmObjectKind::ComputeContext
                | RmObjectKind::GraphicsContext
                | RmObjectKind::VideoContext => {
                    contexts += 1;
                    non_root += 1;
                }
                _ => non_root += 1,
            }
        }
        (clients, contexts, non_root)
    }

    /// Clears all tracked RM clients, objects, and accounting totals, returning
    /// the number of live objects that were removed.
    pub fn clear(&mut self) -> usize {
        let cleared = self.live_count;
        self.slots.clear();
        self.free_list.clear();
        self.by_rm_id.clear();
        self.client_vram.clear();
        self.client_uvm.clear();
        self.total_device_vram_bytes = 0;
        self.total_uvm_bytes = 0;
        self.live_count = 0;
        cleared
    }

    /// Exact sandbox-wide tracked GPU device VRAM bytes (drives snapshot headroom).
    pub const fn total_device_vram_bytes(&self) -> u64 {
        self.total_device_vram_bytes
    }

    /// Exact sandbox-wide tracked UVM allocation bytes.
    pub const fn total_uvm_bytes(&self) -> u64 {
        self.total_uvm_bytes
    }

    /// Combined device VRAM + UVM bytes tracked across the sandbox.
    pub const fn total_tracked_gpu_bytes(&self) -> u64 {
        self.total_device_vram_bytes
            .saturating_add(self.total_uvm_bytes)
    }

    /// Exact tracked GPU device VRAM bytes owned by `client`.
    pub fn client_vram_bytes(&self, client: RmClientHandle) -> u64 {
        self.client_vram.get(&client).copied().unwrap_or(0)
    }

    /// Exact tracked UVM bytes owned by `client`.
    pub fn client_uvm_bytes(&self, client: RmClientHandle) -> u64 {
        self.client_uvm.get(&client).copied().unwrap_or(0)
    }

    fn alloc_slot(&mut self, mut node: RmObjectNode) -> RmSlotHandle {
        if let Some(index) = self.free_list.pop() {
            let slot = &mut self.slots[index as usize];
            // Advance from even (retired) to next odd (live) generation.
            let next_gen = slot.generation.wrapping_add(1) | 1;
            let handle = RmSlotHandle {
                index,
                generation: next_gen,
            };
            node.handle = handle;
            slot.generation = next_gen;
            slot.node = Some(node);
            self.live_count += 1;
            handle
        } else {
            let index = self.slots.len() as u32;
            let handle = RmSlotHandle {
                index,
                generation: 1,
            };
            node.handle = handle;
            self.slots.push(ArenaSlot {
                generation: 1,
                node: Some(node),
            });
            self.live_count += 1;
            handle
        }
    }

    /// Look up a live object by generational arena handle (stale handles return `None`).
    pub fn get_by_slot(&self, handle: RmSlotHandle) -> Option<&RmObjectNode> {
        if !handle.is_live_parity() {
            return None;
        }
        let slot = self.slots.get(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        slot.node.as_ref()
    }

    /// Look up a live object by NVIDIA `(hClient, hObject)` pair.
    pub fn get(&self, client: RmClientHandle, object: RmObjectHandle) -> Option<&RmObjectNode> {
        let handle = *self.by_rm_id.get(&(client, object))?;
        self.get_by_slot(handle)
    }

    /// Look up the generational slot handle for `(hClient, hObject)`.
    pub fn slot_of(&self, client: RmClientHandle, object: RmObjectHandle) -> Option<RmSlotHandle> {
        self.by_rm_id.get(&(client, object)).copied()
    }

    /// Allocate a new root RM client (`hObject == hClient`).
    pub fn create_client(
        &mut self,
        client: RmClientHandle,
    ) -> Result<RmSlotHandle, ObjectTreeError> {
        let root_obj = RmObjectHandle(client.0);
        if self.by_rm_id.contains_key(&(client, root_obj)) {
            return Err(ObjectTreeError::DuplicateClient(client));
        }

        let handle = self.alloc_slot(RmObjectNode {
            handle: RmSlotHandle::default(),
            client,
            object: root_obj,
            parent: None,
            kind: RmObjectKind::RootClient,
            deps: BTreeSet::new(),
            rdeps: BTreeSet::new(),
        });
        self.by_rm_id.insert((client, root_obj), handle);
        self.client_vram.entry(client).or_insert(0);
        self.client_uvm.entry(client).or_insert(0);
        Ok(handle)
    }

    /// Allocate a child RM object under `parent` within `client`.
    pub fn alloc_object(
        &mut self,
        client: RmClientHandle,
        parent: RmObjectHandle,
        object: RmObjectHandle,
        kind: RmObjectKind,
    ) -> Result<RmSlotHandle, ObjectTreeError> {
        if matches!(kind, RmObjectKind::RootClient) {
            return Err(ObjectTreeError::InvalidRootKind);
        }
        let root_key = (client, RmObjectHandle(client.0));
        if !self.by_rm_id.contains_key(&root_key) {
            return Err(ObjectTreeError::UnknownClient(client));
        }
        if self.by_rm_id.contains_key(&(client, object)) {
            return Err(ObjectTreeError::DuplicateObject { client, object });
        }
        let parent_handle = *self
            .by_rm_id
            .get(&(client, parent))
            .ok_or(ObjectTreeError::UnknownParent { client, parent })?;

        // Validate VRAM & UVM accounting with checked arithmetic BEFORE inserting the slot.
        let vram = kind.device_vram_bytes();
        let uvm = kind.uvm_bytes();
        let new_total_vram = self
            .total_device_vram_bytes
            .checked_add(vram)
            .ok_or(ObjectTreeError::AccountingOverflow)?;
        let new_client_vram = self
            .client_vram
            .get(&client)
            .copied()
            .unwrap_or(0)
            .checked_add(vram)
            .ok_or(ObjectTreeError::AccountingOverflow)?;
        let new_total_uvm = self
            .total_uvm_bytes
            .checked_add(uvm)
            .ok_or(ObjectTreeError::AccountingOverflow)?;
        let new_client_uvm = self
            .client_uvm
            .get(&client)
            .copied()
            .unwrap_or(0)
            .checked_add(uvm)
            .ok_or(ObjectTreeError::AccountingOverflow)?;
        new_total_vram
            .checked_add(new_total_uvm)
            .ok_or(ObjectTreeError::AccountingOverflow)?;

        let mut deps = BTreeSet::new();
        deps.insert(parent_handle);

        let handle = self.alloc_slot(RmObjectNode {
            handle: RmSlotHandle::default(),
            client,
            object,
            parent: Some(parent_handle),
            kind,
            deps,
            rdeps: BTreeSet::new(),
        });
        self.by_rm_id.insert((client, object), handle);

        // Wire parent's reverse dependency edge.
        if let Some(parent_node) = self.slots[parent_handle.index as usize].node.as_mut() {
            parent_node.rdeps.insert(handle);
        }

        // Commit checked VRAM & UVM totals.
        self.total_device_vram_bytes = new_total_vram;
        self.client_vram.insert(client, new_client_vram);
        self.total_uvm_bytes = new_total_uvm;
        self.client_uvm.insert(client, new_client_uvm);

        Ok(handle)
    }

    /// Add an arbitrary dependency edge: `dependent` depends on `depends_on`.
    ///
    /// Freeing `depends_on` will recursively cascade-free `dependent` as well.
    pub fn add_dependency(
        &mut self,
        dependent: (RmClientHandle, RmObjectHandle),
        depends_on: (RmClientHandle, RmObjectHandle),
    ) -> Result<(), ObjectTreeError> {
        if dependent == depends_on {
            return Err(ObjectTreeError::SelfDependency {
                client: dependent.0,
                object: dependent.1,
            });
        }
        let dep_handle = *self
            .by_rm_id
            .get(&dependent)
            .ok_or(ObjectTreeError::UnknownObject {
                client: dependent.0,
                object: dependent.1,
            })?;
        let target_handle =
            *self
                .by_rm_id
                .get(&depends_on)
                .ok_or(ObjectTreeError::UnknownObject {
                    client: depends_on.0,
                    object: depends_on.1,
                })?;

        if let Some(dep_node) = self.slots[dep_handle.index as usize].node.as_mut() {
            dep_node.deps.insert(target_handle);
        }
        if let Some(target_node) = self.slots[target_handle.index as usize].node.as_mut() {
            target_node.rdeps.insert(dep_handle);
        }
        Ok(())
    }

    /// Free an RM client and recursively cascade-free every object depending on it.
    pub fn free_client(
        &mut self,
        client: RmClientHandle,
    ) -> Result<CascadeFreeReport, ObjectTreeError> {
        let report = self.free_object(client, RmObjectHandle(client.0))?;
        self.client_vram.remove(&client);
        self.client_uvm.remove(&client);
        Ok(report)
    }

    /// Free an RM object and recursively cascade-free all objects that depend on it
    /// (both descendants via parent edges and arbitrary reverse-dependency edges).
    ///
    /// Returns deferred cleanup actions for the caller to run outside locks.
    pub fn free_object(
        &mut self,
        client: RmClientHandle,
        object: RmObjectHandle,
    ) -> Result<CascadeFreeReport, ObjectTreeError> {
        let root_handle = *self
            .by_rm_id
            .get(&(client, object))
            .ok_or(ObjectTreeError::UnknownObject { client, object })?;

        // Collect transitive closure of reverse dependencies via iterative BFS
        // (immune to stack overflow, diamond dependencies, or accidental cycles).
        let mut to_free = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(root_handle);
        queue.push_back(root_handle);

        while let Some(curr) = queue.pop_front() {
            to_free.push(curr);
            if let Some(node) = self.get_by_slot(curr) {
                for &rdep in &node.rdeps {
                    if visited.insert(rdep) {
                        queue.push_back(rdep);
                    }
                }
            }
        }

        // Retire leaves / dependents first (reverse BFS order) so cleanups run
        // bottom-up before retiring their parents/dependencies.
        let mut report = CascadeFreeReport::default();
        for handle in to_free.into_iter().rev() {
            let slot = &mut self.slots[handle.index as usize];
            if slot.generation != handle.generation {
                continue;
            }
            let Some(node) = slot.node.take() else {
                continue;
            };
            // Advance generation to even (retired) and recycle slot index.
            slot.generation = slot.generation.wrapping_add(1) & !1;
            self.free_list.push(handle.index);
            self.live_count = self.live_count.saturating_sub(1);
            self.by_rm_id.remove(&(node.client, node.object));

            // Detach from surviving dependencies' `rdeps` sets and surviving dependents' `deps`.
            for dep in &node.deps {
                if !visited.contains(dep)
                    && let Some(dep_node) = self.slots[dep.index as usize].node.as_mut()
                {
                    dep_node.rdeps.remove(&handle);
                }
            }

            // Reclaim VRAM & UVM accounting.
            let vram = node.kind.device_vram_bytes();
            if vram > 0 {
                self.total_device_vram_bytes = self.total_device_vram_bytes.saturating_sub(vram);
                if let Some(entry) = self.client_vram.get_mut(&node.client) {
                    *entry = entry.saturating_sub(vram);
                }
                report.reclaimed_device_vram_bytes =
                    report.reclaimed_device_vram_bytes.saturating_add(vram);
            }
            let uvm = node.kind.uvm_bytes();
            if uvm > 0 {
                self.total_uvm_bytes = self.total_uvm_bytes.saturating_sub(uvm);
                if let Some(entry) = self.client_uvm.get_mut(&node.client) {
                    *entry = entry.saturating_sub(uvm);
                }
                report.reclaimed_uvm_bytes = report.reclaimed_uvm_bytes.saturating_add(uvm);
            }

            // Emit deferred cleanup action when applicable.
            match node.kind {
                RmObjectKind::HostPinnedMemory { pin_id } => {
                    report
                        .deferred_cleanups
                        .push(DeferredCleanup::UnpinHostMemory { pin_id });
                }
                RmObjectKind::EventOsDescriptor { broker_fd } => {
                    report
                        .deferred_cleanups
                        .push(DeferredCleanup::CloseEventDescriptor { broker_fd });
                }
                RmObjectKind::ShareableExportHandle => {
                    report
                        .deferred_cleanups
                        .push(DeferredCleanup::ReleaseExportHandle {
                            client: node.client,
                            object: node.object,
                        });
                }
                RmObjectKind::DeviceMemory { bytes } => {
                    report
                        .deferred_cleanups
                        .push(DeferredCleanup::ReleaseDeviceMemory {
                            client: node.client,
                            object: node.object,
                            bytes,
                        });
                }
                RmObjectKind::UvmAllocation { bytes } => {
                    report
                        .deferred_cleanups
                        .push(DeferredCleanup::ReleaseUvmAllocation {
                            client: node.client,
                            object: node.object,
                            bytes,
                        });
                }
                _ => {}
            }

            report.freed_objects.push((node.client, node.object));
        }

        Ok(report)
    }

    /// Audit all live objects and report every blocker that prevents GPU checkpointing.
    ///
    /// Returns `Ok(())` if every tracked object is checkpointable, or `Err(reasons)`
    /// listing all non-checkpointable objects (UVM, Graphics, Video, MIG, IMEX,
    /// ShareableExport, Multicast, MiscNonRestorable).
    pub fn check_checkpointable(&self) -> Result<(), Vec<NonCheckpointableReason>> {
        let mut blockers = Vec::new();
        for &slot_handle in self.by_rm_id.values() {
            if let Some(node) = self.get_by_slot(slot_handle)
                && let Some(reason) = node
                    .kind
                    .non_checkpointable_reason(node.client, node.object)
            {
                blockers.push(reason);
            }
        }
        if blockers.is_empty() {
            Ok(())
        } else {
            Err(blockers)
        }
    }

    /// Capture a plain-data serializable snapshot of the live object tree.
    ///
    /// Objects are ordered parent-before-child so [`Self::from_snapshot`] can
    /// reconstruct the tree cleanly.
    pub fn snapshot_state(&self) -> RmObjectTreeSnapshot {
        // Order roots first, then children in topological parent order.
        let mut ordered_handles = Vec::with_capacity(self.live_count);
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();

        for &h in self.by_rm_id.values() {
            if let Some(node) = self.get_by_slot(h)
                && node.parent.is_none()
                && visited.insert(h)
            {
                queue.push_back(h);
            }
        }
        while let Some(curr) = queue.pop_front() {
            ordered_handles.push(curr);
            if let Some(node) = self.get_by_slot(curr) {
                for &child in &node.rdeps {
                    if let Some(child_node) = self.get_by_slot(child)
                        && child_node.parent == Some(curr)
                        && visited.insert(child)
                    {
                        queue.push_back(child);
                    }
                }
            }
        }
        // Append any remaining nodes defensively.
        for &h in self.by_rm_id.values() {
            if visited.insert(h) {
                ordered_handles.push(h);
            }
        }

        let mut entries = Vec::with_capacity(ordered_handles.len());
        for h in ordered_handles {
            if let Some(node) = self.get_by_slot(h) {
                let parent_obj = node
                    .parent
                    .and_then(|p| self.get_by_slot(p))
                    .map(|p| p.object);
                let mut extra_deps = Vec::new();
                for &dep_h in &node.deps {
                    if Some(dep_h) == node.parent {
                        continue;
                    }
                    if let Some(dep_node) = self.get_by_slot(dep_h) {
                        extra_deps.push((dep_node.client, dep_node.object));
                    }
                }
                entries.push(RmObjectSnapshotEntry {
                    client: node.client,
                    object: node.object,
                    parent: parent_obj,
                    kind: node.kind,
                    extra_deps,
                });
            }
        }

        RmObjectTreeSnapshot {
            entries,
            total_device_vram_bytes: self.total_device_vram_bytes,
            total_uvm_bytes: self.total_uvm_bytes,
        }
    }

    /// Reconstruct an [`RmObjectTree`] from a captured [`RmObjectTreeSnapshot`].
    pub fn from_snapshot(snap: &RmObjectTreeSnapshot) -> Result<Self, ObjectTreeError> {
        let mut tree = Self::new();
        for entry in &snap.entries {
            match entry.kind {
                RmObjectKind::RootClient => {
                    tree.create_client(entry.client)?;
                }
                kind => {
                    let parent = entry.parent.unwrap_or(RmObjectHandle(entry.client.0));
                    tree.alloc_object(entry.client, parent, entry.object, kind)?;
                }
            }
        }
        for entry in &snap.entries {
            for &dep in &entry.extra_deps {
                tree.add_dependency((entry.client, entry.object), dep)?;
            }
        }
        Ok(tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascade_teardown_and_generational_handle_invalidation() {
        let mut tree = RmObjectTree::new();
        let c1 = RmClientHandle(0xC100);
        let root_slot = tree.create_client(c1).unwrap();
        assert!(root_slot.is_live_parity());

        let dev = RmObjectHandle(0x0001);
        let mem = RmObjectHandle(0x0002);
        let ctx = RmObjectHandle(0x0003);
        let pin_obj = RmObjectHandle(0x0004);

        tree.alloc_object(
            c1,
            RmObjectHandle(c1.0),
            dev,
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        let mem_slot = tree
            .alloc_object(c1, dev, mem, RmObjectKind::DeviceMemory { bytes: 64 << 20 })
            .unwrap();
        tree.alloc_object(c1, dev, ctx, RmObjectKind::ComputeContext)
            .unwrap();
        tree.alloc_object(
            c1,
            ctx,
            pin_obj,
            RmObjectKind::HostPinnedMemory { pin_id: PinId(42) },
        )
        .unwrap();

        // Add cross-branch dependency: compute context depends on memory object.
        tree.add_dependency((c1, ctx), (c1, mem)).unwrap();
        assert_eq!(tree.client_vram_bytes(c1), 64 << 20);
        assert_eq!(tree.total_device_vram_bytes(), 64 << 20);
        assert!(tree.check_checkpointable().is_ok());

        // Freeing `mem` must cascade-free `ctx` AND `pin_obj`, emitting UnpinHostMemory!
        let report = tree.free_object(c1, mem).unwrap();
        assert_eq!(report.reclaimed_device_vram_bytes, 64 << 20);
        assert_eq!(tree.total_device_vram_bytes(), 0);
        assert!(report.freed_objects.contains(&(c1, mem)));
        assert!(report.freed_objects.contains(&(c1, ctx)));
        assert!(report.freed_objects.contains(&(c1, pin_obj)));
        assert!(
            report
                .deferred_cleanups
                .contains(&DeferredCleanup::UnpinHostMemory { pin_id: PinId(42) })
        );

        // Stale generational handle must resolve to None even after slot reuse.
        assert!(tree.get_by_slot(mem_slot).is_none());
        let new_slot = tree
            .alloc_object(
                c1,
                dev,
                RmObjectHandle(0x0099),
                RmObjectKind::ComputeContext,
            )
            .unwrap();
        assert_eq!(new_slot.index, mem_slot.index);
        assert_ne!(new_slot.generation, mem_slot.generation);
        assert!(tree.get_by_slot(mem_slot).is_none());
        assert!(tree.get_by_slot(new_slot).is_some());
    }

    #[test]
    fn check_checkpointable_lists_every_blocker() {
        let mut tree = RmObjectTree::new();
        let c1 = RmClientHandle(0xA001);
        let root = RmObjectHandle(c1.0);
        tree.create_client(c1).unwrap();

        let kinds = [
            RmObjectKind::UvmAllocation { bytes: 4096 },
            RmObjectKind::GraphicsContext,
            RmObjectKind::VideoContext,
            RmObjectKind::MigPartitionRef { gi_id: 1, ci_id: 0 },
            RmObjectKind::ImexSession,
            RmObjectKind::ShareableExportHandle,
            RmObjectKind::MulticastObject,
            RmObjectKind::MiscNonRestorable { class_id: 0xDEAD },
        ];
        for (i, kind) in kinds.into_iter().enumerate() {
            tree.alloc_object(c1, root, RmObjectHandle(10 + i as u32), kind)
                .unwrap();
        }

        let reasons = tree.check_checkpointable().unwrap_err();
        assert_eq!(reasons.len(), 8);
    }
}
