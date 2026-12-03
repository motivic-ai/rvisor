//! Digest-commit layouts and the receiver’s manifest memo.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

use rvisor_blob::{BlobError, BlobSlice, BlobStore, Digest, ExtentPacker};
use sha2::{Digest as _, Sha256};

use super::{
    CommitResult, ContextEntry, ContextUploadError, ContextUploadOptions, FileContent,
    IngestOptions, IngestResult, PreparedEntry, PreparedKind, commit_impl, split_parent_name,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextLayout {
    Packed,
    Direct,
    Directory,
    DigestPrefix,
    HybridDirectory,
}

/// A receiver's memo belongs to one store, one layout, and one set of ingest options.
pub struct LayoutReceiver<'a, S: BlobStore + ?Sized> {
    store: &'a S,
    opts: &'a ContextUploadOptions,
    layout: ContextLayout,
    memo: ManifestMemo,
}

impl<'a, S: BlobStore + ?Sized> LayoutReceiver<'a, S> {
    pub fn new(store: &'a S, opts: &'a ContextUploadOptions, layout: ContextLayout) -> Self {
        Self {
            store,
            opts,
            layout,
            memo: ManifestMemo::default(),
        }
    }

    pub fn commit(&mut self, entries: &[ContextEntry]) -> Result<CommitResult, ContextUploadError> {
        let memo = matches!(
            self.layout,
            ContextLayout::Directory | ContextLayout::DigestPrefix | ContextLayout::HybridDirectory
        )
        .then_some(&self.memo);
        commit_impl(self.store, entries, self.opts, self.layout, memo)
    }
}

#[derive(Default)]
pub(super) struct ManifestMemo(Mutex<VecDeque<(Digest, IngestResult)>>);

impl ManifestMemo {
    pub(super) fn insert(&self, key: Digest, res: IngestResult) {
        let mut entries = self.0.lock().unwrap();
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
            .0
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

#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum Group<'a> {
    Directory(&'a str),
    Prefix(u8),
}

impl ContextLayout {
    pub(super) fn prepare<S: BlobStore + ?Sized>(
        self,
        store: &S,
        entries: &mut BTreeMap<String, PreparedEntry>,
        opts: &IngestOptions,
    ) -> Result<(), ContextUploadError> {
        if self == Self::Packed {
            return Ok(());
        }
        let mut groups = BTreeMap::<Group<'_>, Vec<&mut FileContent>>::new();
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
                (Self::HybridDirectory, Ok(len)) if !small => Some(len),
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
                } else {
                    Group::Directory(split_parent_name(path).0)
                };
                groups.entry(group).or_default().push(content);
            }
            // The other large files follow the ordinary ingest split path.
        }
        for files in groups.into_values() {
            let mut packer = ExtentPacker::new(store, opts.blob_cap)?;
            let mut runs = HashMap::new();
            for content in &files {
                let FileContent::DataBlob { size, blob_id } = **content else {
                    unreachable!()
                };
                if let std::collections::hash_map::Entry::Vacant(slot) = runs.entry(blob_id) {
                    let bytes = store.get(&blob_id)?;
                    if bytes.len() as u64 != size {
                        return Err(BlobError::LengthMismatch {
                            expected: size,
                            actual: bytes.len() as u64,
                        }
                        .into());
                    }
                    slot.insert(packer.push(&bytes)?);
                }
            }
            let slices = packer.finish()?;
            for content in files {
                let FileContent::DataBlob { size, blob_id } = *content else {
                    unreachable!()
                };
                *content = FileContent::Stored {
                    size,
                    slices: slices[runs[&blob_id]].clone(),
                };
            }
        }
        Ok(())
    }
}
