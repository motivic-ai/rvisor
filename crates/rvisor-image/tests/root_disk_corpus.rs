#![forbid(unsafe_code)]

//! The root-disk comparison's corpus: the tar is a function of name and seed, and an image
//! ingested from it holds what the manifest says.

use std::collections::BTreeMap;

use rvisor_blob::MemoryStore;
use rvisor_image::json::JsonValue;
use rvisor_image::{
    CORPUS_MANIFEST_FORMAT, CORPUS_XATTR_NAME, CorpusDigest, CorpusManifest, CorpusSpec,
    ImageConfig, ImageInodeId, ImageReader, IngestOptions, InodeKind, ingest_rootfs_tar,
};
use sha2::{Digest as _, Sha256};

fn tar_of(name: &str, seed: u64) -> (Vec<u8>, CorpusManifest) {
    let mut tar = Vec::new();
    let manifest = CorpusSpec::parse(name, seed)
        .unwrap()
        .write_tar(&mut tar)
        .unwrap();
    (tar, manifest)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn tar_is_a_function_of_name_and_seed() {
    let (tar, manifest) = tar_of("files-1000", 11);
    let (again, manifest_again) = tar_of("files-1000", 11);
    assert!(tar == again);
    assert_eq!(manifest, manifest_again);
    assert_eq!(manifest.tar_bytes, tar.len() as u64);
    assert_eq!(manifest.tar_sha256, hex(&Sha256::digest(&tar)));

    let (other_seed, other_manifest) = tar_of("files-1000", 12);
    assert!(tar != other_seed);
    assert_ne!(manifest.first.sha256, other_manifest.first.sha256);
}

#[test]
fn ingested_image_holds_what_the_manifest_says() {
    let (tar, manifest) = tar_of("files-1000", 11);
    let store = MemoryStore::new();
    let image = ingest_rootfs_tar(
        &store,
        tar.as_slice(),
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .unwrap();
    let reader = ImageReader::load(&store, &image.image_id).unwrap();
    let at = |path: &str| {
        reader
            .resolve_path(&format!("/{path}"))
            .unwrap()
            .unwrap_or_else(|| panic!("{path} is missing"))
    };

    let mut kinds = BTreeMap::new();
    let mut regular = std::collections::BTreeSet::new();
    let mut total_bytes = 0;
    let mut stack = vec![ImageInodeId::ROOT];
    while let Some(dir) = stack.pop() {
        for entry in reader.readdir(dir).unwrap() {
            *kinds.entry(entry.kind as u8).or_insert(0u64) += 1;
            match entry.kind {
                InodeKind::Directory => stack.push(entry.inode),
                InodeKind::Regular if regular.insert(entry.inode.raw()) => {
                    total_bytes += reader.getattr(entry.inode).unwrap().size;
                }
                _ => {}
            }
        }
    }
    assert_eq!(manifest.regular_files, 1000);
    assert_eq!(regular.len() as u64, manifest.regular_files);
    assert_eq!(
        kinds[&(InodeKind::Regular as u8)],
        manifest.regular_files + manifest.hard_link_names
    );
    assert_eq!(kinds[&(InodeKind::Directory as u8)], manifest.directories);
    assert_eq!(kinds[&(InodeKind::Symlink as u8)], manifest.symlinks);
    assert_eq!(total_bytes, manifest.total_file_bytes);

    // 256 picked by the seed, and the three one-off files it did not pick.
    let picked: Vec<u64> = manifest.sample.iter().map(|d| d.file.index).collect();
    assert!((256..=259).contains(&picked.len()), "{}", picked.len());
    assert!([1, 997, 998].iter().all(|i| picked.contains(i)));
    assert!(
        manifest
            .sample
            .windows(2)
            .all(|w| w[0].file.index < w[1].file.index)
    );
    let check = |digest: &CorpusDigest| {
        let file = &digest.file;
        let ino = at(&file.path);
        let attr = reader.getattr(ino).unwrap();
        assert_eq!(
            (
                attr.size,
                attr.mode,
                attr.uid,
                attr.gid,
                attr.mtime_sec,
                attr.nlink
            ),
            (
                file.size,
                file.mode,
                file.uid,
                file.gid,
                file.mtime as i64,
                file.nlink
            ),
            "{}",
            file.path
        );
        let content = reader.read_file(&store, ino).unwrap();
        assert_eq!(
            hex(&Sha256::digest(&content)),
            digest.sha256,
            "{}",
            file.path
        );
        assert_eq!(file.link_name.is_some(), file.nlink == 2, "{}", file.path);
        if let Some(link_name) = &file.link_name {
            assert_eq!(at(link_name), ino);
        }
        assert!(
            format!("files-1000 file {}\n", file.index)
                .as_bytes()
                .starts_with(&content[..content.len().min(8)])
        );
    };
    for digest in [&manifest.first, &manifest.middle, &manifest.last]
        .into_iter()
        .chain(&manifest.sample)
    {
        check(digest);
    }
    assert_eq!(
        (manifest.first.file.index, manifest.last.file.index),
        (0, 999)
    );
    assert_eq!(manifest.middle.file.index, 500);

    let first = at("nested/d00/f0000000");
    assert_eq!(at("links/h0000000"), first);
    assert_eq!(
        manifest.first.file.link_name.as_deref(),
        Some("links/h0000000")
    );
    assert_eq!(
        (
            manifest.symlink.path.as_str(),
            manifest.symlink.target.as_str()
        ),
        ("nested/d00/link", "f0000000")
    );
    assert_eq!(reader.getattr(first).unwrap().nlink, 2);
    assert_eq!(
        reader
            .get_xattr(first, CORPUS_XATTR_NAME.as_bytes())
            .unwrap(),
        Some(b"0".as_slice())
    );
    assert_eq!(
        reader.getattr(at("nested/d00/f0000001")).unwrap().mode,
        0o4755
    );
    assert_eq!(reader.readlink(at("nested/d00/link")).unwrap(), b"f0000000");
    assert_eq!(reader.readlink(at("wide/w000/link")).unwrap(), b"f0000800");
    assert!(reader.readdir(at("empty")).unwrap().is_empty());
    assert_eq!(manifest.last.file.path.matches('/').count(), 33);
    at(&format!("names/{}", "n".repeat(255)));
    at("names/space and \u{e9}");
}

#[test]
fn files_are_laid_out_nested_and_wide() {
    let spec = CorpusSpec::parse("files-50000", 11).unwrap();
    let mut per_dir = BTreeMap::new();
    for index in 0..50_000 - 3 {
        let path = spec.file(index).path;
        let (dir, name) = path.rsplit_once('/').unwrap();
        assert_eq!(name, format!("f{index:07}"));
        *per_dir.entry(dir.to_owned()).or_insert(0u64) += 1;
    }
    let nested: Vec<_> = per_dir
        .iter()
        .filter(|(dir, _)| dir.starts_with("nested/"))
        .collect();
    assert_eq!(nested.len(), 313);
    assert!(nested.iter().all(|(dir, _)| dir.matches('/').count() == 2));
    assert_eq!(nested.iter().filter(|(_, n)| **n == 128).count(), 312);
    assert_eq!(per_dir["nested/d04/d56"], 64);
    assert_eq!(per_dir["wide/w000"], 8192);
    assert_eq!(per_dir["wide/w001"], 10_000 - 8192 - 3);
    assert_eq!(per_dir.len(), 315);
}

#[test]
fn manifest_json_parses_and_names_its_format() {
    let (_, manifest) = tar_of("files-1000", 11);
    let json = JsonValue::parse(&manifest.to_json()).unwrap();
    assert_eq!(json.get_str("format"), Some(CORPUS_MANIFEST_FORMAT));
    assert_eq!(json.get_str("name"), Some("files-1000"));
    assert_eq!(
        json.get("regular_files").and_then(JsonValue::as_u64),
        Some(1000)
    );
    assert_eq!(
        json.get_str("tar_sha256"),
        Some(manifest.tar_sha256.as_str())
    );
    let sample = json.get_array("sample").unwrap();
    assert_eq!(sample.len(), manifest.sample.len());
    let symlink = json.get("symlink").unwrap();
    assert_eq!(symlink.get_str("path"), Some("nested/d00/link"));
    assert_eq!(symlink.get_str("target"), Some("f0000000"));
    assert_eq!(
        json.get("first").unwrap().get_str("link_name"),
        Some("links/h0000000")
    );
    assert_eq!(json.get("middle").unwrap().get_str("link_name"), None);
    let last = json.get("last").unwrap();
    assert_eq!(last.get_str("path"), Some(manifest.last.file.path.as_str()));
    assert_eq!(last.get_str("sha256"), Some(manifest.last.sha256.as_str()));
    assert_eq!(last.get("mode").and_then(JsonValue::as_u64), Some(0o444));
}
