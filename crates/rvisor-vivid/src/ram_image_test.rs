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

#[test]
fn plan_missing_ranges_merges_splits_and_refuses_invalid() {
    let low = 8 * PS;
    let high = 8 * PS;
    let regions = [(GuestAddress(0), low), (GuestAddress(0x1_0000_0000), high)];

    // Empty list produces no watches.
    let empty = plan_missing_ranges(&regions, &[], PS).expect("empty missing");
    assert!(empty.merged_image_ranges.is_empty());
    assert!(empty.per_region.is_empty());

    // Adjacent ranges in unsorted order merge and split across the region boundary.
    let planned = plan_missing_ranges(
        &regions,
        &[(low, 2 * PS), (low - 2 * PS, 2 * PS), (PS, PS)],
        PS,
    )
    .expect("plan missing");
    assert_eq!(
        planned.merged_image_ranges,
        vec![(PS, 2 * PS), (low - 2 * PS, low + 2 * PS)]
    );
    assert_eq!(planned.per_region.len(), 2);
    assert_eq!(planned.per_region[0].region_index, 0);
    assert_eq!(planned.per_region[0].image_base, 0);
    assert_eq!(
        planned.per_region[0].ranges,
        vec![(PS, PS), (low - 2 * PS, 2 * PS)]
    );
    assert_eq!(planned.per_region[1].region_index, 1);
    assert_eq!(planned.per_region[1].image_base, low);
    assert_eq!(planned.per_region[1].ranges, vec![(0, 2 * PS)]);

    // Refusals: empty, misaligned offset/len, out of bounds, overflow, overlap.
    assert_eq!(
        plan_missing_ranges(&regions, &[(0, 0)], PS).err(),
        Some(Error::RamPieceEmpty)
    );
    assert_eq!(
        plan_missing_ranges(&regions, &[(1, PS)], PS).err(),
        Some(Error::RamPieceNotAligned {
            field: "image_offset",
            value: 1,
            align: PS,
        })
    );
    assert_eq!(
        plan_missing_ranges(&regions, &[(0, PS + 1)], PS).err(),
        Some(Error::RamPieceNotAligned {
            field: "len",
            value: PS + 1,
            align: PS,
        })
    );
    assert_eq!(
        plan_missing_ranges(&regions, &[(low + high - PS, 2 * PS)], PS).err(),
        Some(Error::RamPieceOutOfBounds {
            image_offset: low + high - PS,
            len: 2 * PS,
            ram_bytes: low + high,
        })
    );
    assert_eq!(
        plan_missing_ranges(&regions, &[(u64::MAX - PS + 1, PS)], PS).err(),
        Some(Error::RamPieceOutOfBounds {
            image_offset: u64::MAX - PS + 1,
            len: PS,
            ram_bytes: low + high,
        })
    );
    assert_eq!(
        plan_missing_ranges(&regions, &[(2 * PS, 2 * PS), (3 * PS, 2 * PS)], PS).err(),
        Some(Error::RamPieceOverlap)
    );
}

#[test]
fn ram_image_two_regions_cross_boundary_and_phase_switch() {
    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::dirty_page_bytes;

    let ps = dirty_page_bytes();
    let ps_usize = ps as usize;
    let region_len = 8 * ps;
    let tmp = TempDir::new("ram-image-two-regions");

    // Backing file with distinct per-page bytes across 6 pages.
    let mut file_bytes = vec![0u8; 6 * ps_usize];
    for p in 0..6usize {
        let fill = 0x40u8.wrapping_add(p as u8);
        file_bytes[p * ps_usize..(p + 1) * ps_usize].fill(fill);
        file_bytes[p * ps_usize..p * ps_usize + 8]
            .copy_from_slice(&(0xa000_0000_0000_0000u64 + p as u64).to_le_bytes());
    }
    let img_path = tmp.path().join("backing.bin");
    fs::write(&img_path, &file_bytes).expect("write backing");
    let file = File::open(&img_path).expect("open backing");

    // 1. Inside `prepare`: unaligned `fill` and `map_piece` crossing the region boundary.
    let ram0 = Arc::new(GuestRam::reserve(region_len).expect("reserve r0"));
    let ram1 = Arc::new(GuestRam::reserve(region_len).expect("reserve r1"));
    let regions = [
        (GuestAddress(0), Arc::clone(&ram0)),
        (GuestAddress(0x1_0000_0000), Arc::clone(&ram1)),
    ];
    let handle = RamImage::new(&regions, ps, vec![(6 * ps, 10 * ps)]).expect("RamImage::new");
    assert_eq!(handle.host_page_size(), ps);

    // `map_piece` across the boundary at `region_len`: 2 pages in r0, 2 pages in r1.
    handle
        .map_piece(region_len - 2 * ps, file.as_fd(), ps, 4 * ps)
        .expect("prepare cross-region map_piece");
    let mut got0 = vec![0u8; 2 * ps_usize];
    let mut got1 = vec![0u8; 2 * ps_usize];
    ram0.read(region_len - 2 * ps, &mut got0).expect("read r0");
    ram1.read(0, &mut got1).expect("read r1");
    assert_eq!(got0.as_slice(), &file_bytes[ps_usize..3 * ps_usize]);
    assert_eq!(got1.as_slice(), &file_bytes[3 * ps_usize..5 * ps_usize]);

    // Unaligned `fill` crossing the boundary inside `prepare`.
    let payload: Vec<u8> = (0..37u8).map(|i| 0x80u8.wrapping_add(i)).collect();
    handle
        .fill(region_len - 13, &payload)
        .expect("prepare unaligned cross-region fill");
    let mut tail0 = [0u8; 13];
    let mut head1 = [0u8; 24];
    ram0.read(region_len - 13, &mut tail0).expect("read tail0");
    ram1.read(0, &mut head1).expect("read head1");
    assert_eq!(&tail0, &payload[..13]);
    assert_eq!(&head1, &payload[13..]);

    // 2. After `prepare`: refusals outside missing and unaligned `fill`, then watched supply
    // crossing the boundary via both `fill` and `map_piece`.
    let ram0 = Arc::new(GuestRam::reserve(region_len).expect("reserve r0 watch"));
    let ram1 = Arc::new(GuestRam::reserve(region_len).expect("reserve r1 watch"));
    let regions = [
        (GuestAddress(0), Arc::clone(&ram0)),
        (GuestAddress(0x1_0000_0000), Arc::clone(&ram1)),
    ];
    let handle = RamImage::new(&regions, ps, vec![(6 * ps, 10 * ps)]).expect("RamImage::new");
    let sentinel = [0x22u8; 16];
    handle
        .fill(ps + 5, &sentinel)
        .expect("prepare sentinel fill");
    handle.start_watching();

    // Outside missing (both wholly outside and straddling) is refused and changes nothing.
    assert_eq!(
        handle.fill(ps, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: ps,
            len: ps,
        })
    );
    assert_eq!(
        handle.fill(5 * ps, &vec![0xeeu8; 2 * ps_usize]),
        Err(Error::RamPieceOutsideMissing {
            image_offset: 5 * ps,
            len: 2 * ps,
        })
    );
    assert_eq!(
        handle.map_piece(ps, file.as_fd(), 0, ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: ps,
            len: ps,
        })
    );
    assert_eq!(
        handle.map_piece(9 * ps, file.as_fd(), 0, 2 * ps),
        Err(Error::RamPieceOutsideMissing {
            image_offset: 9 * ps,
            len: 2 * ps,
        })
    );
    // Unaligned `fill` inside missing is refused, never rounded.
    assert_eq!(
        handle.fill(6 * ps + 1, &vec![0xeeu8; ps_usize]),
        Err(Error::RamPieceNotAligned {
            field: "image_offset",
            value: 6 * ps + 1,
            align: ps,
        })
    );
    assert_eq!(
        handle.fill(6 * ps, &[0xeeu8; 17]),
        Err(Error::RamPieceNotAligned {
            field: "len",
            value: 17,
            align: ps,
        })
    );
    let mut check_sentinel = [0u8; 16];
    ram0.read(ps + 5, &mut check_sentinel)
        .expect("read sentinel");
    assert_eq!(check_sentinel, sentinel);

    // Attach watches on both regions and supply cross-boundary missing pages by `fill` and
    // `map_piece`.
    let w0 = match ram0.watch_missing(&[(6 * ps, 2 * ps)], |_, _| Ok(())) {
        Ok(w) => w,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping userfaultfd cross-region supply check: unsupported");
            return;
        }
        Err(err) => panic!("unexpected watch_missing error on r0: {err:?}"),
    };
    let w1 = ram1
        .watch_missing(&[(0, 2 * ps)], |_, _| Ok(()))
        .expect("watch_missing r1");

    // Supply the middle 2 pages (one in r0, one in r1) by `fill`.
    let fill_span: Vec<u8> = (0..2 * ps_usize)
        .map(|i| (i.wrapping_mul(13).wrapping_add(7)) as u8)
        .collect();
    handle
        .fill(7 * ps, &fill_span)
        .expect("post-prepare cross-region fill");
    let mut r0_page7 = vec![0u8; ps_usize];
    let mut r1_page0 = vec![0u8; ps_usize];
    ram0.read(7 * ps, &mut r0_page7).expect("read r0 page 7");
    ram1.read(0, &mut r1_page0).expect("read r1 page 0");
    assert_eq!(r0_page7.as_slice(), &fill_span[..ps_usize]);
    assert_eq!(r1_page0.as_slice(), &fill_span[ps_usize..]);

    // Supply the full 4-page cross-region range by `map_piece`: already-filled middle 2 pages
    // stay untouched, outer 2 pages (r0 page 6, r1 page 1) take file bytes.
    handle
        .map_piece(6 * ps, file.as_fd(), ps, 4 * ps)
        .expect("post-prepare cross-region map_piece");
    let mut r0_page6 = vec![0u8; ps_usize];
    let mut r1_page1 = vec![0u8; ps_usize];
    ram0.read(6 * ps, &mut r0_page6).expect("read r0 page 6");
    ram0.read(7 * ps, &mut r0_page7).expect("re-read r0 page 7");
    ram1.read(0, &mut r1_page0).expect("re-read r1 page 0");
    ram1.read(ps, &mut r1_page1).expect("read r1 page 1");
    assert_eq!(r0_page6.as_slice(), &file_bytes[ps_usize..2 * ps_usize]);
    assert_eq!(r0_page7.as_slice(), &fill_span[..ps_usize]);
    assert_eq!(r1_page0.as_slice(), &fill_span[ps_usize..]);
    assert_eq!(r1_page1.as_slice(), &file_bytes[4 * ps_usize..5 * ps_usize]);

    w0.stop().expect("stop w0");
    w1.stop().expect("stop w1");
}

/// A change of phase waits for a call in flight, and a closed handle places nothing.
#[test]
fn close_waits_for_a_call_in_flight_and_then_everything_is_refused() {
    use std::time::{Duration, Instant};

    use rvisor_kernel_platform::dirty_page_bytes;

    let ps = dirty_page_bytes();
    let ps_usize = ps as usize;
    let len = 32 * 1024 * 1024u64;
    let tmp = TempDir::new("ram-image-close");
    let file = make_sparse_file(&tmp, "piece.bin", ps);

    let mut in_flight = 0;
    for _ in 0..8 {
        let ram = Arc::new(GuestRam::reserve(len).expect("reserve"));
        let handle = RamImage::new(&[(GuestAddress(0), Arc::clone(&ram))], ps, Vec::new())
            .expect("RamImage::new");
        let bytes = vec![0x5au8; len as usize];
        let filler = {
            let handle = handle.clone();
            std::thread::spawn(move || handle.fill(0, &bytes))
        };
        // Close once the copy has begun, so that it is in flight.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut first = [0u8; 1];
        while first[0] == 0 && !filler.is_finished() && Instant::now() < deadline {
            ram.read(0, &mut first).expect("read first byte");
            std::hint::spin_loop();
        }
        let finished_before_close = filler.is_finished();
        handle.close();

        let mut last = vec![0u8; ps_usize];
        ram.read(len - ps, &mut last).expect("read last page");
        match filler.join().expect("filler thread") {
            Ok(()) => {
                assert!(
                    last.iter().all(|&b| b == 0x5a),
                    "close returned while a fill was still copying"
                );
                if !finished_before_close {
                    in_flight += 1;
                }
            }
            Err(Error::RamImageClosed) => {
                assert!(last.iter().all(|&b| b == 0), "a refused fill placed bytes");
            }
            Err(other) => panic!("unexpected fill result: {other:?}"),
        }

        assert_eq!(handle.fill(0, &[1]), Err(Error::RamImageClosed));
        assert_eq!(
            handle.fill(ps, &vec![2u8; ps_usize]),
            Err(Error::RamImageClosed)
        );
        assert_eq!(
            handle.map_piece(0, file.as_fd(), 0, ps),
            Err(Error::RamImageClosed)
        );
        assert_eq!(
            handle.map_piece(1, file.as_fd(), 0, 0),
            Err(Error::RamImageClosed)
        );
        let mut page0 = vec![0u8; ps_usize];
        let mut page1 = vec![0u8; ps_usize];
        ram.read(0, &mut page0).expect("read page 0");
        ram.read(ps, &mut page1).expect("read page 1");
        assert_eq!(page0, last, "a closed handle changed page 0");
        assert_eq!(page1, last, "a closed handle changed page 1");
    }
    assert!(
        in_flight > 0,
        "no fill was in flight at any close in 8 tries"
    );
}

/// The handle places nothing while its watches are made, serves only the missing ranges
/// once they exist, and places nothing after its owner is dropped or the making failed.
#[test]
fn the_owner_closes_the_handle_around_its_watches() {
    use rvisor_kernel_platform::dirty_page_bytes;

    let ps = dirty_page_bytes();
    let page = vec![0x33u8; ps as usize];
    let tmp = TempDir::new("ram-image-owner");
    let file = make_sparse_file(&tmp, "piece.bin", ps);
    let new_handle = || {
        let ram = Arc::new(GuestRam::reserve(8 * ps).expect("reserve"));
        let handle = RamImage::new(
            &[(GuestAddress(0), Arc::clone(&ram))],
            ps,
            vec![(2 * ps, 4 * ps)],
        )
        .expect("RamImage::new");
        (ram, handle)
    };
    let assert_closed = |handle: &RamImage| {
        for off in [0, 2 * ps] {
            assert_eq!(handle.fill(off, &page), Err(Error::RamImageClosed));
            assert_eq!(
                handle.map_piece(off, file.as_fd(), 0, ps),
                Err(Error::RamImageClosed)
            );
        }
    };

    let (ram, handle) = new_handle();
    let mut owner = WatchedImage::new(handle.clone());
    handle.fill(1, &[7]).expect("fill inside prepare");
    owner
        .watch(|| {
            assert_closed(&handle);
            Ok(Vec::new())
        })
        .expect("watch");
    assert_eq!(
        handle.fill(0, &page),
        Err(Error::RamPieceOutsideMissing {
            image_offset: 0,
            len: ps,
        })
    );
    drop(owner);
    assert_closed(&handle);
    drop(ram);

    let (_ram, handle) = new_handle();
    let mut owner = WatchedImage::new(handle.clone());
    assert_eq!(
        owner.watch(|| Err(Error::RamPieceEmpty)),
        Err(Error::RamPieceEmpty)
    );
    assert_closed(&handle);
    drop(owner);
    assert_closed(&handle);

    let (_ram, handle) = new_handle();
    drop(WatchedImage::new(handle.clone()));
    assert_closed(&handle);

    // The handle does not keep the memory: with the memory gone a handle that was never
    // closed places nothing either.
    let (ram, handle) = new_handle();
    drop(ram);
    assert_closed(&handle);
}

/// The owner closes the handle before its watches end: what a resolver holds is dropped as
/// its watch ends, and a call made from there already finds the handle closed.
#[test]
fn the_owner_closes_the_handle_before_its_watches_end() {
    use std::sync::Mutex;

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::dirty_page_bytes;

    type Seen = Arc<Mutex<Option<Result<(), Error>>>>;
    struct FillOnDrop(RamImage, u64, Seen);
    impl Drop for FillOnDrop {
        fn drop(&mut self) {
            let page = vec![0x44u8; self.1 as usize];
            *self.2.lock().expect("seen lock") = Some(self.0.fill(2 * self.1, &page));
        }
    }

    let ps = dirty_page_bytes();
    let ram = Arc::new(GuestRam::reserve(8 * ps).expect("reserve"));
    let handle = RamImage::new(
        &[(GuestAddress(0), Arc::clone(&ram))],
        ps,
        vec![(2 * ps, 4 * ps)],
    )
    .expect("RamImage::new");
    let seen: Seen = Arc::new(Mutex::new(None));
    let held = FillOnDrop(handle.clone(), ps, Arc::clone(&seen));
    let mut owner = WatchedImage::new(handle);
    let watched = owner.watch(|| {
        let watch = ram
            .watch_missing(&[(2 * ps, 2 * ps)], move |_, _| {
                let _held = &held;
                Ok(())
            })
            .map_err(Error::Platform)?;
        Ok(vec![watch])
    });
    if watched == Err(Error::Platform(PlatformError::Unsupported)) {
        eprintln!("skipping: userfaultfd unsupported");
        return;
    }
    watched.expect("watch");
    assert_eq!(*seen.lock().expect("seen lock"), None);
    drop(owner);
    assert_eq!(
        *seen.lock().expect("seen lock"),
        Some(Err(Error::RamImageClosed))
    );
}
