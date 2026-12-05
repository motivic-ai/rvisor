use std::collections::{BTreeMap, HashMap};
#[cfg(not(unix))]
use std::fs;
use std::fs::File;
use std::io;
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobId, BlobSlice, BlobStore, ExtentPacker};

use crate::error::ImageError;
use crate::format::{ImageXattr, InodeKind};

// ---------------------------------------------------------------------------
// Mutable Filesystem Tree State (Multi-Layer OCI Semantics)
// ---------------------------------------------------------------------------

pub(crate) const ROOT_NODE_IDX: usize = 0;

#[derive(Clone)]
pub(crate) enum FileContent {
    InMemory(Arc<Vec<u8>>),
    /// Region of the owning tree's anonymous spool, shared when context hard links expand.
    Spooled {
        offset: u64,
        len: usize,
    },
    Stored {
        size: u64,
        slices: Vec<BlobSlice>,
    },
    /// Whole file already stored as a single `BlobClass::Data` blob in the store.
    DataBlob {
        size: u64,
        blob_id: BlobId,
    },
    /// Regular file whose payload was packed (or dropped because it was empty) during finalize
    /// Phase 2; only its logical byte size is retained for Phase 3.
    Packed {
        size: u64,
    },
}

impl FileContent {
    pub(crate) fn size(&self) -> u64 {
        match self {
            Self::InMemory(bytes) => bytes.len() as u64,
            Self::Spooled { len, .. } => *len as u64,
            Self::Stored { size, .. } | Self::DataBlob { size, .. } | Self::Packed { size } => {
                *size
            }
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct DirSlot {
    pub(super) node: usize,
    pub(super) created_layer: u32,
    pub(super) touched_layer: u32,
}

pub(crate) enum NodeBody {
    Directory(BTreeMap<Vec<u8>, DirSlot>),
    Regular(FileContent),
    Symlink(Vec<u8>),
    Special,
}

pub(crate) struct Node {
    pub(crate) kind: InodeKind,
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: u32,
    pub(crate) rdev_major: u32,
    pub(crate) rdev_minor: u32,
    pub(crate) body: NodeBody,
    pub(crate) xattrs: Vec<ImageXattr>,
}

#[cfg(unix)]
pub(super) fn anonymous_spool_in_fd(
    dir_fd: BorrowedFd<'_>,
    dir_display: &Path,
) -> io::Result<File> {
    use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("rvisor-image-spool-{pid}-{seq}");
        match openat(dir_fd, name.as_str(), flags, mode) {
            Ok(fd) => {
                let file = File::from(fd);
                unlinkat(dir_fd, name.as_str(), AtFlags::empty()).map_err(|err| {
                    let io_err = io::Error::from(err);
                    io::Error::new(
                        io_err.kind(),
                        format!("unlink ingest spool in {}: {io_err}", dir_display.display()),
                    )
                })?;
                return Ok(file);
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(err) => {
                let io_err = io::Error::from(err);
                return Err(io::Error::new(
                    io_err.kind(),
                    format!("create ingest spool in {}: {io_err}", dir_display.display()),
                ));
            }
        }
    }
}

#[cfg(all(unix, test))]
pub(super) fn anonymous_spool(dir: &Path) -> io::Result<File> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use std::os::fd::AsFd;
    let dir_fd = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| {
        let io_err = io::Error::from(err);
        io::Error::new(
            io_err.kind(),
            format!("create ingest spool in {}: {io_err}", dir.display()),
        )
    })?;
    anonymous_spool_in_fd(dir_fd.as_fd(), dir)
}

#[cfg(not(unix))]
pub(super) fn anonymous_spool(dir: &Path) -> io::Result<File> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut opts = File::options();
    opts.read(true).write(true).create_new(true);
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("rvisor-image-spool-{}-{seq}", std::process::id()));
        match opts.open(&path) {
            Ok(file) => {
                fs::remove_file(path)?;
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("create ingest spool in {}: {e}", dir.display()),
                ));
            }
        }
    }
}

/// Maximum number of distinct payloads tracked per `(fxhash64, len)` bucket during small-file
/// deduplication.
///
/// Bounding the chain keeps worst-case byte-for-byte verification work strictly
/// `O(total_input_bytes)` (`<= 4 * file_len` per file) even under adversarially crafted hash
/// collisions. Any 5th+ distinct colliding payload is packed as its own run without growing the
/// bucket.
pub(super) const SMALL_DEDUPE_MAX_BUCKET_CHAIN: usize = 4;

/// Maximum number of overflow entries beyond the primary slot in a `(fxhash64, len)` bucket.
pub(super) const SMALL_DEDUPE_MAX_OVERFLOW: usize = SMALL_DEDUPE_MAX_BUCKET_CHAIN - 1;

/// High-bit tag in `SmallFileDeduper` source descriptors: when set, the low 63 bits index
/// `SmallFileDeduper::in_mem`; when clear, the value is a byte offset in the anonymous spool file.
pub(super) const SMALL_DEDUPE_IN_MEM_TAG: u64 = 1 << 63;

/// Fast word-at-a-time 64-bit non-cryptographic hash with SplitMix64 finalizer, used for
/// small-file deduplication with exact byte-for-byte verification.
#[inline]
pub(super) fn fxhash64(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let word = u64::from_le_bytes(tail);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(unix)]
pub(super) fn spool_read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    file.read_exact_at(buf, offset)
}

#[cfg(not(unix))]
pub(super) fn spool_read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::io::{Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

pub(super) fn push_packed_run<S: BlobStore + ?Sized>(
    packer: &mut ExtentPacker<'_, S>,
    bytes: &[u8],
) -> Result<u32, ImageError> {
    let run = packer.push(bytes)?;
    u32::try_from(run)
        .ok()
        .filter(|&r| r != u32::MAX)
        .ok_or_else(|| ImageError::InvalidFormat("packed run index exceeds u32".into()))
}

pub(super) enum SmallContentInput<'a> {
    InMemory(Arc<Vec<u8>>),
    Spooled { offset: u64, bytes: &'a [u8] },
}

impl SmallContentInput<'_> {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::InMemory(arc) => arc.as_slice(),
            Self::Spooled { bytes, .. } => bytes,
        }
    }
}

/// Content-deduplication table for Phase 2 small-file packing.
///
/// Keys are `(fxhash64(bytes), len as u32)` with exact byte-for-byte verification against either
/// the retained `in_mem` `Arc<Vec<u8>>` or the on-disk anonymous spool file. Collision chains are
/// capped at [`SMALL_DEDUPE_MAX_BUCKET_CHAIN`] entries so adversarial collisions cannot trigger
/// quadratic verification work.
#[derive(Default)]
pub(super) struct SmallFileDeduper {
    /// First entry for each `(hash, len)` bucket: `(source_tag, run_idx)`.
    primary: HashMap<(u64, u32), (u64, u32)>,
    /// Up to `SMALL_DEDUPE_MAX_OVERFLOW` additional distinct entries for colliding keys.
    overflow: HashMap<(u64, u32), Vec<(u64, u32)>>,
    /// One `Arc<Vec<u8>>` per unique retained in-memory small file, dropped with this table before
    /// `ExtentPacker::finish_packed`.
    pub(super) in_mem: Vec<Arc<Vec<u8>>>,
}

impl SmallFileDeduper {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn dedupe_or_insert<F>(
        &mut self,
        input: SmallContentInput<'_>,
        spool: Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
        pack: F,
    ) -> Result<u32, ImageError>
    where
        F: FnOnce(&[u8]) -> Result<u32, ImageError>,
    {
        let hash = fxhash64(input.as_bytes());
        self.dedupe_or_insert_with_hash(hash, input, spool, verify_scratch, pack)
    }

    pub(super) fn dedupe_or_insert_with_hash<F>(
        &mut self,
        hash: u64,
        input: SmallContentInput<'_>,
        mut spool: Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
        pack: F,
    ) -> Result<u32, ImageError>
    where
        F: FnOnce(&[u8]) -> Result<u32, ImageError>,
    {
        let bytes = input.as_bytes();
        let len = u32::try_from(bytes.len()).map_err(|_| {
            ImageError::InvalidFormat("packable small file length exceeds u32".into())
        })?;
        let key = (hash, len);

        if let Some(&(cand_tag, cand_run)) = self.primary.get(&key) {
            if Self::candidate_matches(&self.in_mem, cand_tag, bytes, &mut spool, verify_scratch)? {
                return Ok(cand_run);
            }
            if let Some(chain) = self.overflow.get(&key) {
                for &(cand_tag, cand_run) in chain {
                    if Self::candidate_matches(
                        &self.in_mem,
                        cand_tag,
                        bytes,
                        &mut spool,
                        verify_scratch,
                    )? {
                        return Ok(cand_run);
                    }
                }
            }
        }

        let run = pack(bytes)?;

        match self.primary.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                let tag = Self::encode_source(&mut self.in_mem, input)?;
                e.insert((tag, run));
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                let chain = self.overflow.entry(key).or_default();
                if chain.len() < SMALL_DEDUPE_MAX_OVERFLOW {
                    let tag = Self::encode_source(&mut self.in_mem, input)?;
                    chain.push((tag, run));
                }
            }
        }

        Ok(run)
    }

    fn candidate_matches(
        in_mem: &[Arc<Vec<u8>>],
        source_tag: u64,
        bytes: &[u8],
        spool: &mut Option<&mut File>,
        verify_scratch: &mut Vec<u8>,
    ) -> io::Result<bool> {
        if source_tag & SMALL_DEDUPE_IN_MEM_TAG != 0 {
            let idx = (source_tag & !SMALL_DEDUPE_IN_MEM_TAG) as usize;
            Ok(in_mem[idx].as_slice() == bytes)
        } else {
            let file = spool.as_mut().expect("spooled dedup entry has a spool");
            verify_scratch.resize(bytes.len(), 0);
            spool_read_exact_at(file, source_tag, verify_scratch)?;
            Ok(verify_scratch.as_slice() == bytes)
        }
    }

    fn encode_source(
        in_mem: &mut Vec<Arc<Vec<u8>>>,
        input: SmallContentInput<'_>,
    ) -> Result<u64, ImageError> {
        match input {
            SmallContentInput::InMemory(arc) => {
                let idx = u64::try_from(in_mem.len())
                    .ok()
                    .filter(|&i| i & SMALL_DEDUPE_IN_MEM_TAG == 0)
                    .ok_or_else(|| {
                        ImageError::InvalidFormat(
                            "in-memory small file count exceeds tag range".into(),
                        )
                    })?;
                in_mem.push(arc);
                Ok(idx | SMALL_DEDUPE_IN_MEM_TAG)
            }
            SmallContentInput::Spooled { offset, .. } => {
                if offset & SMALL_DEDUPE_IN_MEM_TAG != 0 {
                    return Err(ImageError::InvalidFormat(
                        "spool offset exceeds tag range".into(),
                    ));
                }
                Ok(offset)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn bucket_len(&self, hash: u64, len: u32) -> usize {
        let key = (hash, len);
        usize::from(self.primary.contains_key(&key)) + self.overflow.get(&key).map_or(0, Vec::len)
    }
}
