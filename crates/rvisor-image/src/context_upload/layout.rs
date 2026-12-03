//! Digest-commit layouts and the receiver’s memos.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobError, BlobId, BlobSlice, BlobStore, Digest, ExtentPacker};
use sha2::{Digest as _, Sha256};

use super::{
    CommitResult, ContextEntry, ContextUploadError, ContextUploadOptions, FileContent,
    IngestOptions, IngestResult, MAX_CONTEXT_ENTRIES, PreparedEntry, PreparedKind, commit_impl,
    split_parent_name,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextLayout {
    Packed,
    Direct,
    Directory,
    DigestPrefix,
    HybridDirectory,
    HybridFloor { floor: u32 },
}

/// A receiver's memo belongs to one store, one layout, and one set of ingest options.
pub struct LayoutReceiver<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    opts: &'a ContextUploadOptions,
    layout: ContextLayout,
    memo: CommitMemo,
}

impl<'a, S: BlobStore + ?Sized> LayoutReceiver<'a, S> {
    pub fn new(store: &'a S, opts: &'a ContextUploadOptions, layout: ContextLayout) -> Self {
        Self {
            store,
            opts,
            layout,
            memo: CommitMemo::default(),
        }
    }

    pub fn commit(&mut self, entries: &[ContextEntry]) -> Result<CommitResult, ContextUploadError> {
        let memo = matches!(
            self.layout,
            ContextLayout::Directory
                | ContextLayout::DigestPrefix
                | ContextLayout::HybridDirectory
                | ContextLayout::HybridFloor { .. }
        )
        .then_some(&self.memo);
        commit_impl(self.store, entries, self.opts, self.layout, memo)
    }
}

#[derive(Default)]
pub(super) struct CommitMemo {
    manifests: Mutex<VecDeque<(Digest, IngestResult)>>,
    groups: Mutex<GroupMemo>,
}

impl CommitMemo {
    pub(super) fn insert(&self, key: Digest, res: IngestResult) {
        let mut entries = self.manifests.lock().unwrap();
        // Concurrent misses for the same manifest occupy one slot.
        if let Some(pos) = entries.iter().position(|(digest, _)| *digest == key) {
            entries.remove(pos);
        } else if entries.len() == 64 {
            entries.pop_front();
        }
        entries.push_back((key, res));
    }

    pub(super) fn lookup<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        key: Digest,
        uploads: &HashMap<Digest, Option<u64>>,
    ) -> Result<Option<IngestResult>, ContextUploadError> {
        let hit = self
            .manifests
            .lock()
            .unwrap()
            .iter()
            .find(|(digest, _)| *digest == key)
            .copied();
        let Some((_, res)) = hit else {
            return Ok(None);
        };
        // Unreferenced objects may have been collected since the previous commit. The caller
        // already checked every upload. Rebuild if the index or any derived pack has gone.
        match store.get_index(&res.image_id) {
            Ok(env) => {
                for id in env.refs {
                    if !uploads.contains_key(&id.digest) && store.head(&id)?.is_none() {
                        return Ok(None);
                    }
                }
                Ok(Some(res))
            }
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

pub(super) fn manifest_digest(entries: &BTreeMap<String, PreparedEntry>) -> Digest {
    fn field(hash: &mut Sha256, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let mut hash = Sha256::new();
    for (path, entry) in entries {
        field(&mut hash, path.as_bytes());
        hash.update(entry.mode.to_le_bytes());
        hash.update(entry.mtime_sec.to_le_bytes());
        match &entry.kind {
            PreparedKind::Directory => hash.update([0]),
            PreparedKind::Symlink(target) => {
                hash.update([1]);
                field(&mut hash, target);
            }
            PreparedKind::File(FileContent::DataBlob { size, blob_id }) => {
                hash.update([2]);
                hash.update(size.to_le_bytes());
                hash.update(blob_id.digest);
            }
            PreparedKind::File(_) => unreachable!("digest manifest references an uploaded blob"),
        }
    }
    hash.finalize().into()
}

/// Directories that keep a group of their own under the subtree floor.
pub struct FloorGroups {
    roots: HashSet<String>,
}

impl FloorGroups {
    pub fn new<'a>(small_files: impl Iterator<Item = (&'a str, u64)>, floor: u32) -> Self {
        let mut bytes = BTreeMap::<&str, u64>::new();
        for (path, size) in small_files {
            *bytes.entry(split_parent_name(path).0).or_default() += size;
        }
        let mut roots = HashSet::new();
        // A parent sorts before every descendant, including when it has no files of its own.
        while let Some((dir, size)) = bytes.pop_last() {
            if size >= u64::from(floor) || dir.is_empty() {
                roots.insert(dir.to_owned());
            } else {
                *bytes.entry(split_parent_name(dir).0).or_default() += size;
            }
        }
        Self { roots }
    }

    pub fn directory<'a>(&self, path: &'a str) -> &'a str {
        let mut dir = split_parent_name(path).0;
        while !dir.is_empty() && !self.roots.contains(dir) {
            dir = split_parent_name(dir).0;
        }
        dir
    }
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum Group<'a> {
    Directory(&'a str),
    Prefix(u8),
}

struct SmallFile<'a> {
    blob_id: BlobId,
    size: u64,
    content: &'a mut FileContent,
}

fn group_digest(files: &[SmallFile<'_>]) -> Digest {
    let mut hash = Sha256::new();
    for file in files {
        hash.update(file.blob_id.digest);
        hash.update(file.size.to_le_bytes());
    }
    hash.finalize().into()
}

#[derive(Default)]
struct GroupMemo {
    by_digest: HashMap<Digest, Arc<[BlobSlice]>>,
    order: VecDeque<Digest>,
    slice_count: usize,
}

impl GroupMemo {
    fn insert(&mut self, key: Digest, slices: Arc<[BlobSlice]>) {
        // Room for two maximum-sized manifests, including overlapping versions of an edited group.
        const LIMIT: usize = 2 * MAX_CONTEXT_ENTRIES;
        if slices.len() > LIMIT || self.by_digest.contains_key(&key) {
            return;
        }
        while self.slice_count + slices.len() > LIMIT {
            let oldest = self.order.pop_front().unwrap();
            self.slice_count -= self.by_digest.remove(&oldest).unwrap().len();
        }
        self.slice_count += slices.len();
        self.order.push_back(key);
        self.by_digest.insert(key, slices);
    }
}

fn pack_group<S: BlobStore + ?Sized>(
    store: &S,
    files: &[SmallFile<'_>],
    blob_cap: usize,
) -> Result<Arc<[BlobSlice]>, ContextUploadError> {
    let mut packer = ExtentPacker::new(store, blob_cap)?;
    let mut runs = HashMap::new();
    for file in files {
        if let std::collections::hash_map::Entry::Vacant(slot) = runs.entry(file.blob_id) {
            let bytes = store.get(&file.blob_id)?;
            if bytes.len() as u64 != file.size {
                return Err(BlobError::LengthMismatch {
                    expected: file.size,
                    actual: bytes.len() as u64,
                }
                .into());
            }
            slot.insert(packer.push(&bytes)?);
        }
    }
    let packed = packer.finish()?;
    // Every group member is nonempty and smaller than the cap, so its run has one slice.
    Ok(files
        .iter()
        .map(|file| packed[runs[&file.blob_id]][0])
        .collect())
}

fn packs_exist<S: BlobStore + ?Sized>(
    store: &S,
    slices: &[BlobSlice],
    files: &[SmallFile<'_>],
) -> Result<bool, BlobError> {
    let mut checked = HashSet::new();
    for (slice, file) in slices.iter().zip(files) {
        let id = slice.blob_id;
        if id != file.blob_id && checked.insert(id) && store.head(&id)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

impl CommitMemo {
    fn group_slices<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        files: &[SmallFile<'_>],
        blob_cap: usize,
    ) -> Result<Arc<[BlobSlice]>, ContextUploadError> {
        let key = group_digest(files);
        let hit = self.groups.lock().unwrap().by_digest.get(&key).cloned();
        if let Some(slices) = hit
            && packs_exist(store, &slices, files)?
        {
            return Ok(slices);
        }
        let slices = pack_group(store, files, blob_cap)?;
        self.groups.lock().unwrap().insert(key, slices.clone());
        Ok(slices)
    }
}

impl ContextLayout {
    pub(super) fn prepare<S: BlobStore + ?Sized>(
        self,
        store: &S,
        entries: &mut BTreeMap<String, PreparedEntry>,
        opts: &IngestOptions,
        memo: Option<&CommitMemo>,
    ) -> Result<(), ContextUploadError> {
        if self == Self::Packed {
            return Ok(());
        }
        let floor_groups = if let Self::HybridFloor { floor } = self {
            let small_files = entries.iter().filter_map(|(path, entry)| match entry.kind {
                PreparedKind::File(FileContent::DataBlob { size, .. })
                    if size > 0 && size <= opts.pack_limit() as u64 =>
                {
                    Some((path.as_str(), size))
                }
                _ => None,
            });
            Some(FloorGroups::new(small_files, floor))
        } else {
            None
        };
        let mut groups = BTreeMap::<Group<'_>, Vec<SmallFile<'_>>>::new();
        for (path, entry) in entries {
            let PreparedKind::File(content) = &mut entry.kind else {
                continue;
            };
            let FileContent::DataBlob { size, blob_id } = *content else {
                unreachable!()
            };
            let small = size <= opts.pack_limit() as u64;
            // An extent's length is 32 bits. A longer file is an error only where the layout
            // has no other way to store it.
            let direct = match (self, u32::try_from(size)) {
                (Self::Direct, len) => Some(len.map_err(|_| {
                    ContextUploadError::InvalidInput(format!(
                        "file {path:?} exceeds direct extent length"
                    ))
                })?),
                (Self::HybridDirectory | Self::HybridFloor { .. }, Ok(len)) if !small => Some(len),
                _ => None,
            };
            if let Some(len) = direct {
                let slices = if len == 0 {
                    Vec::new()
                } else {
                    vec![BlobSlice {
                        blob_id,
                        offset: 0,
                        len,
                    }]
                };
                *content = FileContent::Stored { size, slices };
            } else if small && size > 0 {
                let group = if self == Self::DigestPrefix {
                    Group::Prefix(blob_id.digest[0])
                } else if let Some(floor_groups) = &floor_groups {
                    Group::Directory(floor_groups.directory(path))
                } else {
                    Group::Directory(split_parent_name(path).0)
                };
                groups.entry(group).or_default().push(SmallFile {
                    blob_id,
                    size,
                    content,
                });
            }
            // The other large files follow the ordinary ingest split path.
        }
        for files in groups.into_values() {
            let slices = match memo {
                Some(memo) => memo.group_slices(store, &files, opts.blob_cap)?,
                None => pack_group(store, &files, opts.blob_cap)?,
            };
            for (file, slice) in files.into_iter().zip(slices.iter()) {
                *file.content = FileContent::Stored {
                    size: file.size,
                    slices: vec![*slice],
                };
            }
        }
        Ok(())
    }
}
