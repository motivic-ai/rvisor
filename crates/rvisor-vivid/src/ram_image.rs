//! Neutral representation of guest RAM image pieces and image-offset translation.
//!
//! This module contains no KVM types so callers such as the storage swath can
//! construct piece lists without pulling in platform details.

#[cfg(any(test, target_arch = "x86_64"))]
use std::fs::File;
use std::os::fd::BorrowedFd;

use crate::error::Error;
use crate::mem::GuestAddress;

/// One page-aligned file range backing a contiguous span of the raw guest RAM image.
///
/// The raw guest RAM image concatenates the architecture's guest RAM regions in
/// ascending guest-physical order with no header or padding. Image ranges not
/// covered by any piece read as zero.
#[derive(Copy, Clone, Debug)]
pub struct RamPiece<'a> {
    /// Byte offset in the raw guest RAM image.
    pub image_offset: u64,
    /// Readable regular file descriptor supplying the bytes.
    pub file: BorrowedFd<'a>,
    /// Byte offset within `file`.
    pub file_offset: u64,
    /// Byte length of the piece.
    pub len: u64,
}

/// One slice of a [`RamPiece`] translated onto a single guest RAM region.
#[derive(Copy, Clone, Debug)]
pub(crate) struct RegionPiece<'a> {
    /// Index into the architecture's ascending guest-physical region list.
    pub region_index: usize,
    /// Byte offset within that region.
    pub region_offset: u64,
    /// File descriptor from the source [`RamPiece`].
    pub file: BorrowedFd<'a>,
    /// Byte offset within `file` for this slice.
    pub file_offset: u64,
    /// Byte length of this slice.
    pub len: u64,
}

/// One sub-range of an image-offset span translated onto a single guest RAM region.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct RegionRange {
    /// Index into the architecture's ascending guest-physical region list.
    pub region_index: usize,
    /// Byte offset within that region.
    pub region_offset: u64,
    /// Byte length within that region.
    pub len: u64,
}

fn total_region_bytes(regions: &[(GuestAddress, u64)]) -> Result<u64, Error> {
    let mut total = 0u64;
    for &(_, len) in regions {
        total = total
            .checked_add(len)
            .ok_or(Error::RamSizeOverflow { bytes: total })?;
    }
    Ok(total)
}

/// Translates `[image_offset, image_offset + len)` over `regions` (in ascending
/// guest-physical order), splitting at region boundaries.
pub(crate) fn translate_image_range(
    regions: &[(GuestAddress, u64)],
    image_offset: u64,
    len: u64,
) -> Result<Vec<RegionRange>, Error> {
    let ram_bytes = total_region_bytes(regions)?;
    let image_end = image_offset
        .checked_add(len)
        .ok_or(Error::RamPieceOutOfBounds {
            image_offset,
            len,
            ram_bytes,
        })?;
    if image_end > ram_bytes {
        return Err(Error::RamPieceOutOfBounds {
            image_offset,
            len,
            ram_bytes,
        });
    }
    if len == 0 {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut cursor = 0u64;
    for (region_index, &(_, region_len)) in regions.iter().enumerate() {
        let region_end = cursor + region_len;
        let lo = image_offset.max(cursor);
        let hi = image_end.min(region_end);
        if lo < hi {
            out.push(RegionRange {
                region_index,
                region_offset: lo - cursor,
                len: hi - lo,
            });
        }
        cursor = region_end;
    }
    Ok(out)
}

/// Validates `pieces` against `regions` and `page_size`, checking alignment,
/// image bounds, non-overlap, and backing file lengths, then splits each piece
/// across region boundaries.
#[cfg(any(test, target_arch = "x86_64"))]
pub(crate) fn plan_ram_pieces<'a>(
    regions: &[(GuestAddress, u64)],
    pieces: &[RamPiece<'a>],
    page_size: u64,
) -> Result<Vec<RegionPiece<'a>>, Error> {
    if page_size == 0 {
        return Err(Error::RamPieceNotAligned {
            field: "len",
            value: 0,
            align: page_size,
        });
    }
    let ram_bytes = total_region_bytes(regions)?;

    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(pieces.len());
    for piece in pieces {
        if piece.len == 0 {
            return Err(Error::RamPieceEmpty);
        }
        if !piece.image_offset.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "image_offset",
                value: piece.image_offset,
                align: page_size,
            });
        }
        if !piece.file_offset.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "file_offset",
                value: piece.file_offset,
                align: page_size,
            });
        }
        if !piece.len.is_multiple_of(page_size) {
            return Err(Error::RamPieceNotAligned {
                field: "len",
                value: piece.len,
                align: page_size,
            });
        }
        let image_end =
            piece
                .image_offset
                .checked_add(piece.len)
                .ok_or(Error::RamPieceOutOfBounds {
                    image_offset: piece.image_offset,
                    len: piece.len,
                    ram_bytes,
                })?;
        if image_end > ram_bytes {
            return Err(Error::RamPieceOutOfBounds {
                image_offset: piece.image_offset,
                len: piece.len,
                ram_bytes,
            });
        }
        spans.push((piece.image_offset, image_end));
    }

    spans.sort_unstable_by_key(|&(start, _)| start);
    for pair in spans.windows(2) {
        if let &[(_, first_end), (second_start, _)] = pair
            && first_end > second_start
        {
            return Err(Error::RamPieceOverlap);
        }
    }

    for piece in pieces {
        let dup = piece
            .file
            .try_clone_to_owned()
            .map_err(|e| Error::Io(e.kind()))?;
        let file = File::from(dup);
        let meta = file.metadata().map_err(|e| Error::Io(e.kind()))?;
        if !meta.is_file() {
            return Err(Error::RamPieceNotRegularFile);
        }
        let file_len = meta.len();
        let Some(file_end) = piece.file_offset.checked_add(piece.len) else {
            return Err(Error::RamPieceFileTooShort {
                file_offset: piece.file_offset,
                len: piece.len,
                file_len,
            });
        };
        if i64::try_from(file_end).is_err() || file_end > file_len {
            return Err(Error::RamPieceFileTooShort {
                file_offset: piece.file_offset,
                len: piece.len,
                file_len,
            });
        }
    }

    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        let ranges = translate_image_range(regions, piece.image_offset, piece.len)?;
        let mut consumed = 0u64;
        for range in ranges {
            out.push(RegionPiece {
                region_index: range.region_index,
                region_offset: range.region_offset,
                file: piece.file,
                file_offset: piece.file_offset + consumed,
                len: range.len,
            });
            consumed += range.len;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::fs::{self, File};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};

    use super::*;

    const PS: u64 = 4096;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-ram-image-{tag}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_sparse_file(dir: &TempDir, name: &str, len: u64) -> File {
        let path = dir.path().join(name);
        let file = File::create(&path).expect("create file");
        file.set_len(len).expect("set_len");
        File::open(&path).expect("open file")
    }

    #[test]
    fn translate_and_plan_split_across_x86_64_region_boundary() {
        let low = 0xd000_0000u64;
        let high = 0x20_0000u64;
        let regions = [(GuestAddress(0), low), (GuestAddress(0x1_0000_0000), high)];
        let total = low + high;

        let tmp = TempDir::new("split");
        let f = make_sparse_file(&tmp, "img.bin", total);

        // Whole-image piece splits into both regions.
        let planned = plan_ram_pieces(
            &regions,
            &[RamPiece {
                image_offset: 0,
                file: f.as_fd(),
                file_offset: 0,
                len: total,
            }],
            PS,
        )
        .expect("plan whole image");
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].region_index, 0);
        assert_eq!(planned[0].region_offset, 0);
        assert_eq!(planned[0].file_offset, 0);
        assert_eq!(planned[0].len, low);
        assert_eq!(planned[1].region_index, 1);
        assert_eq!(planned[1].region_offset, 0);
        assert_eq!(planned[1].file_offset, low);
        assert_eq!(planned[1].len, high);

        // Piece crossing the boundary advances file_offset into region 1.
        let cross = plan_ram_pieces(
            &regions,
            &[RamPiece {
                image_offset: low - PS,
                file: f.as_fd(),
                file_offset: 3 * PS,
                len: 4 * PS,
            }],
            PS,
        )
        .expect("plan cross boundary");
        assert_eq!(cross.len(), 2);
        assert_eq!(cross[0].region_index, 0);
        assert_eq!(cross[0].region_offset, low - PS);
        assert_eq!(cross[0].file_offset, 3 * PS);
        assert_eq!(cross[0].len, PS);
        assert_eq!(cross[1].region_index, 1);
        assert_eq!(cross[1].region_offset, 0);
        assert_eq!(cross[1].file_offset, 4 * PS);
        assert_eq!(cross[1].len, 3 * PS);

        // Empty piece list is valid (all-zero image).
        assert!(
            plan_ram_pieces(&regions, &[], PS)
                .expect("empty")
                .is_empty()
        );

        // Adjacent non-overlapping pieces in reverse order succeed.
        let adj = plan_ram_pieces(
            &regions,
            &[
                RamPiece {
                    image_offset: 2 * PS,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                },
                RamPiece {
                    image_offset: PS,
                    file: f.as_fd(),
                    file_offset: PS,
                    len: PS,
                },
            ],
            PS,
        )
        .expect("adjacent pieces");
        assert_eq!(adj.len(), 2);
    }

    #[test]
    fn plan_ram_pieces_refuses_every_invalid_case() {
        let regions = [(GuestAddress(0), 8 * PS)];
        let tmp = TempDir::new("refusals");
        let f = make_sparse_file(&tmp, "small.bin", 4 * PS);
        let dir = File::open(tmp.path()).expect("open dir");

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: 0,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceEmpty)
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 1,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 512,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "file_offset",
                value: 512,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS + 1,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "len",
                value: PS + 1,
                align: PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 6 * PS,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: 3 * PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: 6 * PS,
                len: 3 * PS,
                ram_bytes: 8 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: u64::MAX - PS + 1,
                    file: f.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: u64::MAX - PS + 1,
                len: PS,
                ram_bytes: 8 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[
                    RamPiece {
                        image_offset: 2 * PS,
                        file: f.as_fd(),
                        file_offset: 0,
                        len: 2 * PS,
                    },
                    RamPiece {
                        image_offset: PS,
                        file: f.as_fd(),
                        file_offset: 0,
                        len: 2 * PS,
                    },
                ],
                PS,
            )
            .err(),
            Some(Error::RamPieceOverlap)
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: f.as_fd(),
                    file_offset: 2 * PS,
                    len: 3 * PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceFileTooShort {
                file_offset: 2 * PS,
                len: 3 * PS,
                file_len: 4 * PS,
            })
        );

        assert_eq!(
            plan_ram_pieces(
                &regions,
                &[RamPiece {
                    image_offset: 0,
                    file: dir.as_fd(),
                    file_offset: 0,
                    len: PS,
                }],
                PS,
            )
            .err(),
            Some(Error::RamPieceNotRegularFile)
        );
    }
}
