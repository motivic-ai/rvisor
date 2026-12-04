use core::marker::PhantomData;
use core::sync::atomic::Ordering;

use rvisor_kernel_core::ObjectKind;

use crate::handle::Handle;

use super::config::{MAX_LIVE_GEN, TableId};
use super::core::Table;

/// Validated, resolved reference to a live slot within a [`Table<K>`], bound
/// to the lifetime of an [`OnlinePin`].
///
/// Resolving a [`Handle<K>`] once into a `LiveSlot` lets callers access
/// multiple `atomic` or `frozen` columns of the same row with only a single
/// generation check and chunk lookup.
#[derive(Copy, Clone)]
pub struct LiveSlot<'a, K: ObjectKind> {
    pub(crate) table_id: TableId,
    pub(crate) handle: Handle<K>,
    pub(crate) chunk_idx: usize,
    pub(crate) slot_in_chunk: usize,
    pub(super) _lifetime: PhantomData<&'a ()>,
}

impl<K: ObjectKind> LiveSlot<'_, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    #[inline]
    pub fn index(&self) -> u32 {
        self.handle.index
    }
}

/// Exclusive handle to a freshly allocated, **unpublished** slot whose header
/// generation is still even.
///
/// Columns (`frozen`, `guarded`, `private`, `atomic`) may be initialized while
/// holding `&mut DraftSlot`. Calling [`Self::publish`] stores the new odd
/// generation with `Ordering::Release` and returns the live [`Handle<K>`].
/// Dropping a `DraftSlot` without calling `publish` returns the slot cleanly.
pub struct DraftSlot<'a, K: ObjectKind> {
    pub(super) table: &'a Table<K>,
    pub(super) thread_mag_idx: usize,
    pub(super) index: u32,
    pub(crate) chunk_idx: usize,
    pub(crate) slot_in_chunk: usize,
    pub(super) even_gen: u32,
    pub(super) published: bool,
}

impl<'a, K: ObjectKind> DraftSlot<'a, K> {
    #[inline]
    pub fn table_id(&self) -> TableId {
        self.table.table_id
    }

    /// The row index that will be published.
    #[inline]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Preview the [`Handle<K>`] that [`Self::publish`] will return (useful for
    /// self-referential structures or pre-recording an owner handle before
    /// publication).
    #[inline]
    pub fn preview_handle(&self) -> Handle<K> {
        Handle::from_raw_parts(self.index, self.even_gen + 1)
    }

    /// Publish this slot by storing its new odd generation with
    /// `Ordering::Release`, making it visible to readers and lock guards.
    pub fn publish(mut self) -> Handle<K> {
        let new_odd = self.even_gen + 1;
        debug_assert!((new_odd & 1) == 1 && new_odd <= MAX_LIVE_GEN);
        let hdr_ptr = self
            .table
            .headers
            .slot_ptr_split(self.chunk_idx, self.slot_in_chunk)
            .expect("draft chunk must be present");
        // SAFETY: Slot is exclusively owned by this `DraftSlot`; Release store
        // publishes all column initializations done before `publish()`.
        unsafe {
            (*hdr_ptr).generation.store(new_odd, Ordering::Release);
        }
        self.published = true;
        Handle::from_raw_parts(self.index, new_odd)
    }
}

impl<K: ObjectKind> Drop for DraftSlot<'_, K> {
    fn drop(&mut self) {
        if !self.published {
            self.table.abort_draft_slot(self.thread_mag_idx, self.index);
        }
    }
}
