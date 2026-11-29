//! Software dirty-page tracking for warden writes to guest backing memory.
//!
//! Warden writes bypass guest page tables, so neither host write-protection
//! faults nor native KVM dirty logs observe them. Every warden write records
//! the affected 4 KiB [`DirtyPage`]s here; snapshot and live-migration passes
//! drain the set and merge it with platform/host dirty logs.

use std::collections::BTreeSet;

use rvisor_kernel_core::{DirtyFrames, DirtyRange, RegionId};

/// Identifies a single 4 KiB page inside a host backing region.
///
/// The page covers byte range `[page * 4096, (page + 1) * 4096)` of `region`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct DirtyPage {
    pub region: RegionId,
    pub page: u32,
}

impl DirtyPage {
    #[inline]
    pub const fn new(region: RegionId, page: u32) -> Self {
        Self { region, page }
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

    /// Inserts a contiguous range of pages `[start_page, start_page + page_count)` in `region`.
    pub fn insert_range(&mut self, region: RegionId, start_page: u32, page_count: u32) {
        let end = start_page.saturating_add(page_count);
        for page in start_page..end {
            self.pages.insert(DirtyPage::new(region, page));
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
    /// directly into `self`.
    pub fn merge_platform_frames(&mut self, platform_dirty: &DirtyFrames) {
        for range in &platform_dirty.ranges {
            if range.page_count == 0 {
                continue;
            }
            let Ok(start_page) = u32::try_from(range.page_offset) else {
                continue;
            };
            let end_u64 = range.page_offset.saturating_add(range.page_count);
            let end_incl = end_u64.saturating_sub(1).min(u32::MAX as u64) as u32;
            for page in start_page..=end_incl {
                self.pages.insert(DirtyPage::new(range.region, page));
            }
        }
    }

    /// Merges a 4 KiB dirty bitmap matching [`rvisor_kernel_core::Host::dirty_pages`]
    /// (LSB of `bitmap[i / 64]` corresponds to page `page_offset + i`).
    pub fn merge_host_bitmap(
        &mut self,
        region: RegionId,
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
                    self.pages.insert(DirtyPage::new(region, page));
                }
                bits &= bits - 1;
            }
        }
    }

    /// Projects this set into coalesced [`DirtyFrames`] ranges in canonical ascending order.
    pub fn to_dirty_frames(&self) -> DirtyFrames {
        let mut ranges: Vec<DirtyRange> = Vec::new();
        for &dp in &self.pages {
            if let Some(last) = ranges.last_mut()
                && last.region == dp.region
                && last.page_offset.checked_add(last.page_count) == Some(dp.page as u64)
            {
                last.page_count += 1;
                continue;
            }
            ranges.push(DirtyRange {
                region: dp.region,
                page_offset: dp.page as u64,
                page_count: 1,
            });
        }
        DirtyFrames { ranges }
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
        let r1 = RegionId(10);
        let r2 = RegionId(20);
        set.insert(DirtyPage::new(r1, 2));

        // Platform dirty ranges: (r1, 2..3) [duplicate], (r2, 5..7) [two pages], empty range [ignored].
        let platform = DirtyFrames {
            ranges: vec![
                DirtyRange {
                    region: r1,
                    page_offset: 2,
                    page_count: 1,
                },
                DirtyRange {
                    region: r2,
                    page_offset: 5,
                    page_count: 2,
                },
                DirtyRange {
                    region: r2,
                    page_offset: 99,
                    page_count: 0,
                },
            ],
        };
        set.merge_platform_frames(&platform);

        // Host bitmap for 70 pages starting at page_offset 100:
        // word 0 has bits 0 and 63 set -> pages 100 and 163.
        // word 1 has bits 5 and 20 set -> page 169 is in range (< 70), bit 20 (rel=84 >= 70) must be ignored!
        let bitmap = [(1u64 << 0) | (1u64 << 63), (1u64 << 5) | (1u64 << 20)];
        set.merge_host_bitmap(r1, 100, 70, &bitmap);

        let pages = set.into_vec();
        assert_eq!(
            pages,
            vec![
                DirtyPage::new(r1, 2),
                DirtyPage::new(r1, 100),
                DirtyPage::new(r1, 163),
                DirtyPage::new(r1, 169),
                DirtyPage::new(r2, 5),
                DirtyPage::new(r2, 6),
            ]
        );
    }

    #[test]
    fn to_dirty_frames_coalesces_contiguous_ranges_per_region() {
        let mut set = DirtyPageSet::new();
        set.insert_range(RegionId(1), 4, 3); // 4, 5, 6
        set.insert(DirtyPage::new(RegionId(1), 10));
        set.insert_range(RegionId(2), 0, 2); // 0, 1
        let projected = set.to_dirty_frames();
        assert_eq!(
            projected.ranges,
            vec![
                DirtyRange {
                    region: RegionId(1),
                    page_offset: 4,
                    page_count: 3,
                },
                DirtyRange {
                    region: RegionId(1),
                    page_offset: 10,
                    page_count: 1,
                },
                DirtyRange {
                    region: RegionId(2),
                    page_offset: 0,
                    page_count: 2,
                },
            ]
        );

        let mut roundtrip = DirtyPageSet::new();
        roundtrip.merge_platform_frames(&projected);
        assert_eq!(roundtrip, set);
    }
}
