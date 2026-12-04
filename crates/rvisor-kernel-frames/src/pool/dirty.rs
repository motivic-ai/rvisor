use rvisor_kernel_core::DirtyFrames;

use crate::dirty::{DirtyPage, DirtyPageSet};
use crate::error::FrameError;

use super::{ExtentId, ExtentPool, ExtentSlice};

impl ExtentPool {
    /// Resolves `(extent, rel_page)` to its canonical [`DirtyPage`] identity `(RegionId, region_page)`.
    pub fn dirty_page_for(&self, extent: ExtentId, rel_page: u32) -> Result<DirtyPage, FrameError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state.extents.get(&extent).ok_or(FrameError::NotResident)?;
        if !entry.refs.is_range_resident(rel_page, 1) {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        Ok(DirtyPage::new(
            region.region_id(),
            entry.region_base_page + rel_page,
        ))
    }

    /// Explicitly marks every 4 KiB page covered by `slice` dirty in the software
    /// dirty bitmap.
    ///
    /// Used by `rvisor-kernel-mm` whenever a guest fault installs or upgrades a
    /// writable mapping in-place on an existing extent (e.g., breaking snapshot
    /// write-protection after `FrozenExtentHold` drops on platforms without
    /// hardware dirty tracking such as `PtracePlatform` / `SeccompTrapPlatform`).
    pub fn mark_slice_dirty(&self, slice: ExtentSlice) -> Result<(), FrameError> {
        if slice.page_count == 0 {
            return Ok(());
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let abs_start = entry.region_base_page + slice.start_page;
        let abs_end = abs_start + slice.page_count;
        region.mark_pages_dirty(abs_start, abs_end);
        Ok(())
    }

    /// Clears software dirty bits for every 4 KiB page covered by `slice` (software
    /// tracking only — not hardware dirty tracking or `detached_dirty`). The caller
    /// must exclude concurrent writers and `drain_dirty` calls on `slice`.
    pub fn clear_slice_dirty(&self, slice: ExtentSlice) -> Result<(), FrameError> {
        if slice.page_count == 0 {
            return Ok(());
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let abs_start = entry.region_base_page + slice.start_page;
        let abs_end = abs_start + slice.page_count;
        region.clear_pages_dirty(abs_start, abs_end);
        Ok(())
    }

    /// Non-destructive check of whether `(extent, rel_page)` is currently marked dirty
    /// in the software dirty set.
    pub fn is_page_dirty(&self, extent: ExtentId, rel_page: u32) -> bool {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let Some(entry) = state.extents.get(&extent) else {
            return false;
        };
        if !entry.refs.is_range_resident(rel_page, 1) {
            return false;
        }
        let Some(region) = state.regions.get(&entry.region_id) else {
            return false;
        };
        region.is_page_dirty(entry.region_base_page + rel_page)
    }

    /// Drains and returns every 4 KiB page written by the warden since the last drain,
    /// clearing the software dirty tracker cleanly for the next snapshot/migration pass.
    pub fn drain_dirty(&self) -> DirtyPageSet {
        let mut out = DirtyPageSet::new();
        {
            let state = self.state.read().expect("ExtentPool lock poisoned");
            for region in state.regions.values() {
                region.drain_dirty_into(&mut out);
            }
            let mut detached = self
                .detached_dirty
                .lock()
                .expect("detached_dirty lock poisoned");
            if !detached.is_empty() {
                out.merge(&detached);
                detached.clear();
            }
        }
        out
    }

    /// Drains the software dirty set and merges a platform-native [`DirtyFrames`] log
    /// (e.g., from `Platform::take_dirty`) in one pass.
    pub fn drain_dirty_with_platform(&self, platform_dirty: Option<&DirtyFrames>) -> DirtyPageSet {
        let mut set = self.drain_dirty();
        if let Some(frames) = platform_dirty {
            set.merge_platform_frames(frames);
        }
        set
    }
}
