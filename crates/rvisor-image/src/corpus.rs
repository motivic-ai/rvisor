//! Deterministic file trees for the root-disk comparison.
//!
//! A corpus is a function of its name and a seed. It is written as a root filesystem tar, so
//! owners, modes, times, links and xattrs come from the archive and making one needs neither
//! root nor a particular host filesystem. A [`CorpusManifest`] says what is in it.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{self, Read, Write};

use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};

use crate::json::push_json_string;

/// The `format` field of a manifest.
pub const CORPUS_MANIFEST_FORMAT: &str = "rvisor-root-disk-corpus/1";
pub const DEFAULT_CORPUS_SEED: u64 = 1971;
/// Files picked by the seed for a manifest's `sample`. The sample also always has the setuid
/// file and the two files under `names/`.
pub const CORPUS_SAMPLE_FILES: u64 = 256;
/// The xattr every 1,024th file carries; its value is the file's index in decimal.
pub const CORPUS_XATTR_NAME: &str = "user.rvisor.corpus";
/// The mtime of every directory and symlink; a file's is this plus its index.
pub const CORPUS_MTIME_EPOCH: u64 = 1_700_000_000;

const FILES_PER_LEAF: u64 = 128;
const DIRS_PER_PARENT: u64 = 64;
const FILES_PER_WIDE_DIR: u64 = 8192;
const HARD_LINK_EVERY: u64 = 512;
const XATTR_EVERY: u64 = 1024;
const MIN_FILES: u64 = 16;
/// Far past any corpus worth writing, and small enough that no layout arithmetic can overflow.
const MAX_FILES: u64 = 1 << 32;
const PAYLOAD_FILES: u64 = 2000;
const DEEP_LEVELS: u32 = 32;
const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const LARGE_FILE: u64 = 4 * MIB;
const TEXT_ALPHABET: &[u8; 16] = b"etaoin shrdlu\n-.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorpusKind {
    /// `files-<n>`: that many small regular files, four fifths in nested directories of 128
    /// and one fifth in directories of 8,192.
    Files(u64),
    /// `payload`: 2,000 files, about 7.4 GiB, most of it in a few large ones.
    Payload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CorpusSpec {
    pub kind: CorpusKind,
    pub seed: u64,
}

/// One regular file of a corpus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusFile {
    pub index: u64,
    pub path: String,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    /// 2 when the file has a second name, `link_name`.
    pub nlink: u32,
    pub link_name: Option<String>,
    pub has_xattr: bool,
}

/// One of the corpus's symlinks: `link` in the directory of the first file, pointing at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusSymlink {
    pub path: String,
    pub target: String,
}

/// A [`CorpusFile`] with the SHA-256 of its content, in hex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusDigest {
    pub file: CorpusFile,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpusManifest {
    pub name: String,
    pub seed: u64,
    pub regular_files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub hard_link_names: u64,
    pub total_file_bytes: u64,
    pub tar_bytes: u64,
    pub tar_sha256: String,
    pub first: CorpusDigest,
    pub middle: CorpusDigest,
    pub last: CorpusDigest,
    pub symlink: CorpusSymlink,
    /// Ascending by index.
    pub sample: Vec<CorpusDigest>,
}

impl CorpusSpec {
    /// `files-<n>` with `n` from 16 to 2^32, or `payload`.
    pub fn parse(name: &str, seed: u64) -> Option<Self> {
        let kind = match name.strip_prefix("files-") {
            Some(n) if !n.starts_with('0') => CorpusKind::Files(
                n.parse()
                    .ok()
                    .filter(|n| (MIN_FILES..=MAX_FILES).contains(n))?,
            ),
            Some(_) => return None,
            None if name == "payload" => CorpusKind::Payload,
            None => return None,
        };
        Some(Self { kind, seed })
    }

    pub fn name(&self) -> String {
        match self.kind {
            CorpusKind::Files(n) => format!("files-{n}"),
            CorpusKind::Payload => "payload".to_owned(),
        }
    }

    pub fn file_count(&self) -> u64 {
        match self.kind {
            CorpusKind::Files(n) => n,
            CorpusKind::Payload => PAYLOAD_FILES,
        }
    }

    /// The file with this index, `0..file_count()`.
    pub fn file(&self, index: u64) -> CorpusFile {
        assert!(index < self.file_count(), "corpus file index out of range");
        let linked = index.is_multiple_of(HARD_LINK_EVERY);
        CorpusFile {
            index,
            path: self.path(index),
            size: self.size(index),
            mode: if index == 1 {
                0o4755
            } else {
                [0o644, 0o755, 0o600, 0o444][(index % 4) as usize]
            },
            uid: if index % 8 == 3 { 1000 } else { 0 },
            gid: if index % 8 == 3 { 1000 } else { 0 },
            mtime: CORPUS_MTIME_EPOCH + index,
            nlink: if linked { 2 } else { 1 },
            link_name: linked.then(|| format!("links/h{index:07}")),
            has_xattr: index.is_multiple_of(XATTR_EVERY),
        }
    }

    /// The content of `file`, the same bytes however it is read.
    pub fn content(&self, file: &CorpusFile) -> CorpusContent {
        CorpusContent {
            head: format!("{} file {}\n", self.name(), file.index).into_bytes(),
            key: mix(self.seed ^ 0x636f_6e74_656e_7400, file.index),
            index: file.index,
            size: file.size,
            pos: 0,
            word: (u64::MAX, 0),
        }
    }

    /// The indices a manifest's `sample` describes.
    pub fn sample_indices(&self) -> BTreeSet<u64> {
        let n = self.file_count();
        let mut out = BTreeSet::new();
        let mut k = 0;
        while (out.len() as u64) < CORPUS_SAMPLE_FILES.min(n) {
            out.insert(mix(self.seed ^ 0x7361_6d70_6c65_0000, k) % n);
            k += 1;
        }
        out.extend([1, n - 3, n - 2]);
        out
    }

    /// Writes the corpus to `out` as an uncompressed root filesystem tar.
    pub fn write_tar<W: Write>(&self, out: W) -> io::Result<CorpusManifest> {
        let n = self.file_count();
        let (first, middle, last) = (0, n / 2, n - 1);
        let mut digested = self.sample_indices();
        digested.extend([first, middle, last]);

        let mut out = HashingWriter {
            inner: out,
            hasher: Sha256::new(),
            len: 0,
        };
        let mut tar = Builder::new(&mut out);
        let mut dirs = BTreeSet::new();
        let mut digests = Vec::with_capacity(digested.len());
        let (mut symlinks, mut hard_link_names, mut total_file_bytes) = (0, 0, 0);

        ensure_dirs(&mut tar, &mut dirs, "empty")?;
        ensure_dirs(&mut tar, &mut dirs, "links")?;
        for index in 0..n {
            let file = self.file(index);
            let (parent, leaf_name) = file
                .path
                .rsplit_once('/')
                .expect("corpus path has a parent");
            let special = index + 3 >= n;
            if ensure_dirs(&mut tar, &mut dirs, parent)? && !special {
                let mut header = header(EntryType::Symlink, 0o777, 0, CORPUS_MTIME_EPOCH, 0);
                tar.append_link(&mut header, format!("{parent}/link"), leaf_name)?;
                symlinks += 1;
            }
            if file.has_xattr {
                let key = format!("SCHILY.xattr.{CORPUS_XATTR_NAME}");
                tar.append_pax_extensions([(key.as_str(), index.to_string().as_bytes())])?;
            }
            let mut header = header(
                EntryType::Regular,
                file.mode,
                file.uid,
                file.mtime,
                file.size,
            );
            let mut content = HashingReader {
                inner: self.content(&file),
                hasher: digested.contains(&index).then(Sha256::new),
            };
            tar.append_data(&mut header, &file.path, &mut content)?;
            total_file_bytes += file.size;
            if let Some(link_name) = &file.link_name {
                let mut header = header_like(EntryType::Link, &file);
                tar.append_link(&mut header, link_name, &file.path)?;
                hard_link_names += 1;
            }
            if let Some(hasher) = content.hasher {
                digests.push(CorpusDigest {
                    file,
                    sha256: hex(&hasher.finalize()),
                });
            }
        }
        tar.finish()?;
        drop(tar);

        let digest_of = |index: u64| {
            digests
                .iter()
                .find(|d| d.file.index == index)
                .expect("digested index")
                .clone()
        };
        let sample = self.sample_indices();
        let first = digest_of(first);
        let (parent, leaf_name) = first.file.path.rsplit_once('/').expect("parent");
        Ok(CorpusManifest {
            name: self.name(),
            seed: self.seed,
            regular_files: n,
            directories: dirs.len() as u64,
            symlinks,
            hard_link_names,
            total_file_bytes,
            tar_bytes: out.len,
            tar_sha256: hex(&out.hasher.finalize()),
            symlink: CorpusSymlink {
                path: format!("{parent}/link"),
                target: leaf_name.to_owned(),
            },
            first,
            middle: digest_of(middle),
            last: digest_of(last),
            sample: digests
                .iter()
                .filter(|d| sample.contains(&d.file.index))
                .cloned()
                .collect(),
        })
    }

    fn path(&self, index: u64) -> String {
        let n = self.file_count();
        if index == n - 3 {
            return format!("names/{}", "n".repeat(255));
        }
        if index == n - 2 {
            return "names/space and \u{e9}".to_owned();
        }
        if index == n - 1 {
            let mut path = "deep".to_owned();
            for level in 1..=DEEP_LEVELS {
                write!(path, "/l{level:02}").expect("write to string");
            }
            return path + "/leaf";
        }
        match self.kind {
            CorpusKind::Payload => format!("payload/p{:02}/f{index:07}", index / FILES_PER_LEAF),
            CorpusKind::Files(_) => {
                let nested = n * 4 / 5;
                if index >= nested {
                    let dir = (index - nested) / FILES_PER_WIDE_DIR;
                    return format!("wide/w{dir:03}/f{index:07}");
                }
                let leaves = nested.div_ceil(FILES_PER_LEAF);
                let mut depth = 1;
                while DIRS_PER_PARENT.pow(depth) < leaves {
                    depth += 1;
                }
                let leaf = index / FILES_PER_LEAF;
                let mut path = "nested".to_owned();
                for level in (0..depth).rev() {
                    let digit = leaf / DIRS_PER_PARENT.pow(level) % DIRS_PER_PARENT;
                    write!(path, "/d{digit:02}").expect("write to string");
                }
                write!(path, "/f{index:07}").expect("write to string");
                path
            }
        }
    }

    fn size(&self, index: u64) -> u64 {
        match self.kind {
            CorpusKind::Payload => match index {
                0 => 2048 * MIB,
                1..=4 => 512 * MIB,
                5..=36 => 64 * MIB,
                37..=292 => 4 * MIB,
                _ => 256 * KIB,
            },
            CorpusKind::Files(_) => {
                let h = mix(self.seed, index);
                let r = h >> 8;
                match h % 100 {
                    0..70 => 1 + r % (2 * KIB),
                    70..95 => 2 * KIB + 1 + r % (6 * KIB),
                    _ => 8 * KIB + 1 + r % (24 * KIB),
                }
            }
        }
    }
}

/// A file's bytes: a line naming its index, then generated text or noise by position. A file
/// of 4 MiB or more changes kind every MiB and every fourth MiB of it is zeros.
pub struct CorpusContent {
    head: Vec<u8>,
    key: u64,
    index: u64,
    size: u64,
    pos: u64,
    word: (u64, u64),
}

impl CorpusContent {
    fn byte_at(&mut self, pos: u64) -> u8 {
        if let Some(b) = self.head.get(pos as usize) {
            return *b;
        }
        let large = self.size >= LARGE_FILE;
        let chunk = pos / MIB;
        if large && chunk % 4 == 3 {
            return 0;
        }
        if self.word.0 != pos / 8 {
            self.word = (pos / 8, mix(self.key, pos / 8));
        }
        let b = (self.word.1 >> (8 * (pos % 8))) as u8;
        let text = if large {
            chunk.is_multiple_of(2)
        } else {
            self.index.is_multiple_of(2)
        };
        if text {
            TEXT_ALPHABET[(b & 15) as usize]
        } else {
            b
        }
    }
}

impl Read for CorpusContent {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(self.size - self.pos) as usize;
        for b in &mut buf[..n] {
            *b = self.byte_at(self.pos);
            self.pos += 1;
        }
        Ok(n)
    }
}

impl CorpusManifest {
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        let _ = write!(
            out,
            "  \"format\": \"{CORPUS_MANIFEST_FORMAT}\",\n  \"name\": "
        );
        push_json_string(&mut out, &self.name);
        let _ = write!(
            out,
            ",\n  \"seed\": {},\n  \"regular_files\": {},\n  \"directories\": {},\n  \"symlinks\": {},\n  \"hard_link_names\": {},\n  \"total_file_bytes\": {},\n  \"tar_bytes\": {},\n  \"tar_sha256\": \"{}\",\n  \"xattr_name\": \"{CORPUS_XATTR_NAME}\"",
            self.seed,
            self.regular_files,
            self.directories,
            self.symlinks,
            self.hard_link_names,
            self.total_file_bytes,
            self.tar_bytes,
            self.tar_sha256,
        );
        for (key, digest) in [
            ("first", &self.first),
            ("middle", &self.middle),
            ("last", &self.last),
        ] {
            let _ = write!(out, ",\n  \"{key}\": ");
            push_file(&mut out, digest);
        }
        out.push_str(",\n  \"symlink\": {\"path\": ");
        push_json_string(&mut out, &self.symlink.path);
        out.push_str(", \"target\": ");
        push_json_string(&mut out, &self.symlink.target);
        out.push_str("},\n  \"sample\": [");
        for (i, digest) in self.sample.iter().enumerate() {
            out.push_str(if i == 0 { "\n    " } else { ",\n    " });
            push_file(&mut out, digest);
        }
        out.push_str("\n  ]\n}\n");
        out
    }
}

fn push_file(out: &mut String, digest: &CorpusDigest) {
    let file = &digest.file;
    let _ = write!(out, "{{\"index\": {}, \"path\": ", file.index);
    push_json_string(out, &file.path);
    let _ = write!(
        out,
        ", \"size\": {}, \"sha256\": \"{}\", \"mode\": {}, \"uid\": {}, \"gid\": {}, \"mtime\": {}, \"nlink\": {}, \"xattr\": {}",
        file.size,
        digest.sha256,
        file.mode,
        file.uid,
        file.gid,
        file.mtime,
        file.nlink,
        file.has_xattr,
    );
    if let Some(link_name) = &file.link_name {
        out.push_str(", \"link_name\": ");
        push_json_string(out, link_name);
    }
    out.push('}');
}

/// Emits every directory of `path` not yet in `dirs`. True when `path` itself was new.
fn ensure_dirs<W: Write>(
    tar: &mut Builder<W>,
    dirs: &mut BTreeSet<String>,
    path: &str,
) -> io::Result<bool> {
    if dirs.contains(path) {
        return Ok(false);
    }
    for (end, _) in path.match_indices('/').chain([(path.len(), "")]) {
        let dir = &path[..end];
        if dirs.insert(dir.to_owned()) {
            let mut header = header(EntryType::Directory, 0o755, 0, CORPUS_MTIME_EPOCH, 0);
            tar.append_data(&mut header, format!("{dir}/"), io::empty())?;
        }
    }
    Ok(true)
}

fn header(kind: EntryType, mode: u32, owner: u32, mtime: u64, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_uid(owner.into());
    header.set_gid(owner.into());
    header.set_mtime(mtime);
    header.set_size(size);
    header
}

fn header_like(kind: EntryType, file: &CorpusFile) -> Header {
    header(kind, file.mode, file.uid, file.mtime, 0)
}

/// splitmix64's finaliser over `a` and a counter `b`.
fn mix(a: u64, b: u64) -> u64 {
    let mut z = a.wrapping_add(b.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").expect("write to string");
    }
    out
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<R> {
    inner: R,
    hasher: Option<Sha256>,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_parse_and_round_trip() {
        for name in [
            "files-16",
            "files-1000",
            "files-2000000",
            "files-4294967296",
            "payload",
        ] {
            assert_eq!(CorpusSpec::parse(name, 7).unwrap().name(), name);
        }
        for bad in [
            "files-",
            "files-15",
            "files-0100",
            "files-4294967297",
            "files-18446744073709551615",
            "files-18446744073709551616",
            "files-x",
            "payload-2",
            "",
        ] {
            assert_eq!(CorpusSpec::parse(bad, 7), None, "{bad}");
        }
    }

    #[test]
    fn payload_sizes_sum_to_what_the_docs_say() {
        let spec = CorpusSpec::parse("payload", 1).unwrap();
        let total: u64 = (0..spec.file_count()).map(|i| spec.file(i).size).sum();
        assert_eq!(
            total,
            (2048 + 4 * 512 + 32 * 64 + 256 * 4) * MIB + 1707 * 256 * KIB
        );
    }

    #[test]
    fn file_sizes_stay_in_range_and_near_three_kib_on_average() {
        let spec = CorpusSpec::parse("files-50000", DEFAULT_CORPUS_SEED).unwrap();
        let sizes: Vec<u64> = (0..50_000).map(|i| spec.file(i).size).collect();
        assert!(sizes.iter().all(|s| (1..=32 * KIB).contains(s)));
        let mean = sizes.iter().sum::<u64>() / 50_000;
        assert!((2800..3300).contains(&mean), "mean {mean}");
    }

    #[test]
    fn content_does_not_depend_on_how_it_is_read() {
        let spec = CorpusSpec::parse("payload", 3).unwrap();
        let mut file = spec.file(40);
        file.size = 5 * MIB;
        let mut whole = Vec::new();
        spec.content(&file).read_to_end(&mut whole).unwrap();
        assert_eq!(whole.len() as u64, file.size);
        assert!(whole.starts_with(b"payload file 40\n"));
        assert!(
            whole[3 * MIB as usize..4 * MIB as usize]
                .iter()
                .all(|b| *b == 0)
        );
        assert!(
            whole[4 * MIB as usize..]
                .iter()
                .all(|b| TEXT_ALPHABET.contains(b))
        );
        assert!(
            whole[MIB as usize..2 * MIB as usize]
                .iter()
                .any(|b| *b >= 0x80)
        );

        let mut pieces = Vec::new();
        let mut content = spec.content(&file);
        let mut buf = [0u8; 4099];
        loop {
            let n = content.read(&mut buf[..1 + pieces.len() % 4099]).unwrap();
            if n == 0 {
                break;
            }
            pieces.extend_from_slice(&buf[..n]);
        }
        assert!(pieces == whole);
    }
}
