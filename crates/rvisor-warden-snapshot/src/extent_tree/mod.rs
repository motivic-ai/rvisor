#![forbid(unsafe_code)]

//! Persistent copy-on-write B-tree extent tree (`IndexKind::ExtentTreeNode`).
//!
//! Every snapshot — both `Delta` and `Full` — writes a single self-contained
//! persistent CoW extent tree whose root names every live memory/file extent
//! `(object_id, page_start, page_count) -> ExtentBacking` directly:
//! - **Written as a delta:** only dirty extent runs are updated, and only the
//!   tree nodes along the path from changed leaves to the root are rewritten;
//!   clean subtrees keep their exact existing `BlobId`s untouched.
//! - **Read as a whole:** restoring at depth 1, 10, or 100 never walks a chain
//!   of parent manifests — it opens the snapshot's single root node and
//!   resolves any `(object_id, page)` in O(log N) hops.
//! - **Envelope-only GC invariant:** every child node `BlobId` and every data
//!   `BlobId` referenced by a node is stored in `IndexEnvelope.refs` and
//!   addressed by `u32` `ref_index` inside the binary payload.

use rvisor_kernel_frames::PAGE_SIZE;

use crate::error::SnapshotError;

mod node;
mod reader;
mod writer;

#[cfg(test)]
mod tests;

pub use node::{ExtentBacking, ExtentEntry, ExtentTreeNode, ExtentUpdate, InternalChild};
pub use reader::ExtentTreeReader;
pub use writer::{ExtentTreeWriteStats, ExtentTreeWriter};

/// Binary magic header for a multi-object warden [`ExtentTreeNode`] payload (`"RVWT"`),
/// distinct from `rvisor_blob::EXTENT_TREE_MAGIC` (`"RVET"`).
pub const EXTENT_TREE_MAGIC: [u8; 4] = rvisor_protocol::magic::WARDEN_EXTENT_TREE_MAGIC;

/// Wire version for the current extent-tree node layout.
pub const EXTENT_TREE_VERSION: u16 = 2;

/// Default maximum leaf entries per [`ExtentTreeNode::Leaf`] (~2–3 KiB/node).
pub const DEFAULT_MAX_LEAF_ENTRIES: usize = 64;

/// Default maximum children per [`ExtentTreeNode::Internal`] (~3.4 KiB/node).
pub const DEFAULT_MAX_INTERNAL_CHILDREN: usize = 64;

/// Strict upper bound on persistent CoW extent-tree depth enforced on read/write
/// traversals to prevent stack overflow or infinite loops on corrupt/malicious blobs.
///
/// Even at the minimum branching factor of 4, depth 16 spans `4^16 > 4 billion` leaves.
pub const MAX_TREE_DEPTH: u32 = 16;

pub(super) const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

/// Object-space namespaces packed into `object_id: u64` top 4 bits so address
/// spaces, file contents, GPU memory, and shared anonymous regions share one
/// unified extent tree cleanly.
pub const OBJECT_NS_ADDRESS_SPACE: u64 = 0u64 << 60;
pub const OBJECT_NS_FILE_CONTENT: u64 = 1u64 << 60;
pub const OBJECT_NS_GPU_MEMORY: u64 = 2u64 << 60;
pub const OBJECT_NS_SHARED_ANON: u64 = 3u64 << 60;
/// Image-root inode restored directly from the manifest's content-addressed filesystem.
pub const OBJECT_NS_IMAGE_FILE: u64 = 4u64 << 60;
pub(crate) fn is_image_file(oid: u64) -> bool {
    oid & OBJECT_NS_MASK == OBJECT_NS_IMAGE_FILE
}
pub(crate) fn image_file_inode(oid: u64) -> Option<u32> {
    if is_image_file(oid) {
        u32::try_from(oid & OBJECT_ID_MASK)
            .ok()
            .filter(|&ino| ino != 0)
    } else {
        None
    }
}
const OBJECT_NS_MASK: u64 = 0xFu64 << 60;
const OBJECT_ID_MASK: u64 = (1u64 << 60) - 1;

/// Build a canonical extent-tree `object_id` for an address space.
#[inline]
pub const fn address_space_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_ADDRESS_SPACE | (raw_id & OBJECT_ID_MASK)
}

/// Build a canonical extent-tree `object_id` for a `FileContent`.
#[inline]
pub const fn file_content_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_FILE_CONTENT | (raw_id & OBJECT_ID_MASK)
}

/// Build a canonical extent-tree `object_id` for GPU memory.
#[inline]
pub const fn gpu_memory_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_GPU_MEMORY | (raw_id & OBJECT_ID_MASK)
}

/// Build a canonical extent-tree `object_id` for a shared anonymous `MAP_SHARED` region.
#[inline]
pub const fn shared_anon_object_id(raw_id: u64) -> u64 {
    OBJECT_NS_SHARED_ANON | (raw_id & OBJECT_ID_MASK)
}

/// Returns `true` if `oid` belongs to the [`OBJECT_NS_SHARED_ANON`] namespace.
#[inline]
pub const fn is_shared_anon_object_id(oid: u64) -> bool {
    (oid & OBJECT_NS_MASK) == OBJECT_NS_SHARED_ANON
}

/// Extract the raw shared-anonymous identifier from `oid`, or `None` if `oid` is
/// in another namespace.
#[inline]
pub const fn shared_anon_raw_id(oid: u64) -> Option<u64> {
    if is_shared_anon_object_id(oid) {
        Some(oid & OBJECT_ID_MASK)
    } else {
        None
    }
}

/// Tunable branching factors for persistent CoW extent trees.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExtentTreeConfig {
    pub max_leaf_entries: usize,
    pub max_internal_children: usize,
}

impl Default for ExtentTreeConfig {
    fn default() -> Self {
        Self {
            max_leaf_entries: DEFAULT_MAX_LEAF_ENTRIES,
            max_internal_children: DEFAULT_MAX_INTERNAL_CHILDREN,
        }
    }
}

impl ExtentTreeConfig {
    pub(crate) fn validate(self) -> Result<(), SnapshotError> {
        if self.max_leaf_entries < 4 {
            return Err(SnapshotError::InvalidArgument(
                "ExtentTreeConfig.max_leaf_entries must be >= 4".into(),
            ));
        }
        if self.max_internal_children < 4 {
            return Err(SnapshotError::InvalidArgument(
                "ExtentTreeConfig.max_internal_children must be >= 4".into(),
            ));
        }
        Ok(())
    }
}

/// Ordered key identifying a 4 KiB page inside a logical guest object.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ExtentKey {
    pub object_id: u64,
    pub page_start: u64,
}

impl ExtentKey {
    pub const MIN: Self = Self {
        object_id: 0,
        page_start: 0,
    };

    #[inline]
    pub const fn new(object_id: u64, page_start: u64) -> Self {
        Self {
            object_id,
            page_start,
        }
    }
}
