//! Software dirty-page tracking for warden writes to guest backing memory.
//!
//! Warden writes bypass guest page tables, so neither host write-protection
//! faults nor native KVM dirty logs observe them. Every warden write records
//! the affected 4 KiB [`DirtyPage`]s here; snapshot and live-migration passes
//! drain the set and merge it with platform/host dirty logs.

use std::collections::BTreeSet;

use rvisor_kernel_core::{BackingId, DirtyFrames};

/// Identifies a single 4 KiB page inside a host backing region.
///
/// The page covers byte range `[page * 4096, (page + 1) * 4096)` of `backing`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct DirtyPage {
    pub backing: BackingId,
    pub page: u32,
}

impl DirtyPage {
    #[inline]
    pub const fn new(backing: BackingId, page: u32) -> Self {
        Self { backing, page }
    }

    /// Byte offset of this 4 KiB page within its backing region.
    #[inline]
    pub const fn byte_offset(self) -> u64 {
        (self.page as u64) * (crate::PAGE_SIZE as u64)
    }
}

/// Deduplicated, ordered set of dirty 4 KiB pages produced by draining the
/// software dirty tracker or merging with platform/host dirty logs.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirtyPageSet {
    pages: BTreeSet<DirtyPage>,
}

impl DirtyPageSet {
    /// Creates an empty dirty page set.
    #[inline]
    pub fn new() -> Self {
        Self {
            pages: BTreeSet::new(),
        }
    }

    /// Inserts a single dirty 4 KiB page. Returns `true` if newly inserted.
    #[inline]
    pub fn insert(&mut self, page: DirtyPage) -> bool {
        self.pages.insert(page)
    }

    /// Inserts a contiguous range of pages `[start_page, start_page + page_count)` in `backing`.
    pub fn insert_range(&mut self, backing: BackingId, start_page: u32, page_count: u32) {
        let end = start_page.saturating_add(page_count);
        for page in start_page..end {
            self.pages.insert(DirtyPage::new(backing, page));
        }
    }

    /// Returns `true` if `page` is marked dirty in this set.
    #[inline]
    pub fn contains(&self, page: DirtyPage) -> bool {
        self.pages.contains(&page)
    }

    /// Number of unique dirty 4 KiB pages in this set.
    #[inline]
    pub fn len(&self) -> usize {
        self.pages.len()
    }

    /// Returns `true` if no pages are recorded.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Removes all entries from the set.
    #[inline]
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    /// Merges another [`DirtyPageSet`] into `self`.
    pub fn merge(&mut self, other: &Self) {
        self.pages.extend(other.pages.iter().copied());
    }

    /// Merges a platform-native [`DirtyFrames`] log (e.g., from `Platform::take_dirty`)
    /// into `self` by resolving each platform frame index to its [`DirtyPage`].
    ///
    /// Frames for which `resolve` returns `None` are skipped.
    pub fn merge_platform_frames<F>(&mut self, platform_dirty: &DirtyFrames, mut resolve: F)
    where
        F: FnMut(u64) -> Option<DirtyPage>,
    {
        for &frame in &platform_dirty.frames {
            if let Some(page) = resolve(frame) {
                self.pages.insert(page);
            }
        }
    }

    /// Merges a 4 KiB dirty bitmap matching [`rvisor_kernel_core::Host::dirty_pages`]
    /// (LSB of `bitmap[i / 64]` corresponds to page `page_offset + i`).
    pub fn merge_host_bitmap(
        &mut self,
        backing: BackingId,
        page_offset: u32,
        page_count: u32,
        bitmap: &[u64],
    ) {
        for (word_idx, &word) in bitmap.iter().enumerate() {
            let mut bits = word;
            let base_i = word_idx.saturating_mul(64);
            if base_i >= page_count as usize {
                break;
            }
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let rel = base_i + tz;
                if rel >= page_count as usize {
                    break;
                }
                if let Some(page) = page_offset.checked_add(rel as u32) {
                    self.pages.insert(DirtyPage::new(backing, page));
                }
                bits &= bits - 1;
            }
        }
    }

    /// Projects this set into a [`DirtyFrames`] list using `to_frame`.
    pub fn to_dirty_frames<F>(&self, mut to_frame: F) -> DirtyFrames
    where
        F: FnMut(DirtyPage) -> Option<u64>,
    {
        let mut frames = Vec::with_capacity(self.pages.len());
        for &page in &self.pages {
            if let Some(frame) = to_frame(page) {
                frames.push(frame);
            }
        }
        DirtyFrames { frames }
    }

    /// Iterates over all dirty pages in canonical ascending order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = DirtyPage> + '_ {
        self.pages.iter().copied()
    }

    /// Consumes the set and returns all dirty pages in canonical ascending order.
    #[inline]
    pub fn into_vec(self) -> Vec<DirtyPage> {
        self.pages.into_iter().collect()
    }
}

impl IntoIterator for DirtyPageSet {
    type Item = DirtyPage;
    type IntoIter = std::collections::btree_set::IntoIter<DirtyPage>;

    fn into_iter(self) -> Self::IntoIter {
        self.pages.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_platform_frames_and_host_bitmap_deduplicates_and_clamps() {
        let mut set = DirtyPageSet::new();
        let b1 = BackingId(10);
        let b2 = BackingId(20);
        set.insert(DirtyPage::new(b1, 2));

        // Platform dirty frames: frame 102 maps to (b1, 2) [duplicate], frame 205 -> (b2, 5), frame 999 -> None.
        let platform = DirtyFrames {
            frames: vec![102, 205, 999],
        };
        set.merge_platform_frames(&platform, |f| match f {
            102 => Some(DirtyPage::new(b1, 2)),
            205 => Some(DirtyPage::new(b2, 5)),
            _ => None,
        });

        // Host bitmap for 70 pages starting at page_offset 100:
        // word 0 has bits 0 and 63 set -> pages 100 and 163.
        // word 1 has bits 5 and 20 set -> page 169 is in range (< 70), bit 20 (rel=84 >= 70) must be ignored!
        let bitmap = [(1u64 << 0) | (1u64 << 63), (1u64 << 5) | (1u64 << 20)];
        set.merge_host_bitmap(b1, 100, 70, &bitmap);

        let pages = set.into_vec();
        assert_eq!(
            pages,
            vec![
                DirtyPage::new(b1, 2),
                DirtyPage::new(b1, 100),
                DirtyPage::new(b1, 163),
                DirtyPage::new(b1, 169),
                DirtyPage::new(b2, 5),
            ]
        );
    }

    #[test]
    fn to_dirty_frames_projects_and_filters() {
        let mut set = DirtyPageSet::new();
        set.insert_range(BackingId(1), 4, 3);
        let projected = set.to_dirty_frames(|dp| {
            if dp.page == 5 {
                None
            } else {
                Some(dp.backing.0 * 1000 + dp.page as u64)
            }
        });
        assert_eq!(projected.frames, vec![1004, 1006]);
    }
}
