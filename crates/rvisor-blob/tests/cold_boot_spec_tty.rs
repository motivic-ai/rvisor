#![forbid(unsafe_code)]

//! `ColdBootSpec::tty`: the bytes of a spec without it, and what readers do with one that has it.

use rvisor_blob::{
    BlobClass, BlobError, BlobStore, COLD_BOOT_SPEC_VERSION, COLD_BOOT_SPEC_VERSION_FLAGS,
    ColdBootSpec, ENVELOPE_MAGIC, ENVELOPE_VERSION, IndexEnvelope, IndexKind, MemoryStore,
    hash_data, hash_index,
};

fn spec(tty: bool) -> ColdBootSpec {
    ColdBootSpec {
        image: hash_data(b"image"),
        argv: vec!["/bin/bash".into(), "-l".into()],
        env: vec!["TERM=xterm".into()],
        tty,
    }
}

fn string_list(out: &mut Vec<u8>, items: &[&str]) {
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        out.extend_from_slice(&(item.len() as u32).to_le_bytes());
        out.extend_from_slice(item.as_bytes());
    }
}

/// The encoding as it was before the field existed, written out by hand.
fn bytes_before_tty() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
    out.extend_from_slice(&(IndexKind::Spec as u16).to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&hash_data(b"image").to_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    string_list(&mut out, &["/bin/bash", "-l"]);
    string_list(&mut out, &["TERM=xterm"]);
    out
}

#[test]
fn spec_without_tty_keeps_the_bytes_and_digest_it_had_before_the_field() {
    let old = bytes_before_tty();
    assert_eq!(spec(false).encode().unwrap(), old);
    assert_eq!(ColdBootSpec::decode(&old).unwrap(), spec(false));

    let store = MemoryStore::new();
    let (id, _) = store.put_cold_boot_spec(&spec(false)).unwrap();
    assert_eq!(id, hash_index(&old));
}

#[test]
fn spec_with_tty_is_version_2_with_trailing_flags_and_round_trips() {
    let old = bytes_before_tty();
    let payload_at = old.len() - spec(false).to_envelope().unwrap().payload.len();

    let mut expected = old.clone();
    expected[payload_at..payload_at + 2].copy_from_slice(&2u16.to_le_bytes());
    expected.extend_from_slice(&1u32.to_le_bytes());

    let encoded = spec(true).encode().unwrap();
    assert_eq!(encoded, expected);
    assert_eq!(ColdBootSpec::decode(&encoded).unwrap(), spec(true));
    assert_eq!(COLD_BOOT_SPEC_VERSION, 1);
    assert_eq!(COLD_BOOT_SPEC_VERSION_FLAGS, 2);

    let store = MemoryStore::new();
    let (id, _) = store.put_cold_boot_spec(&spec(true)).unwrap();
    assert_eq!(id.tag.class(), BlobClass::Index);
    assert_ne!(id, hash_index(&old));
    assert_eq!(store.get_cold_boot_spec(&id).unwrap(), spec(true));
}

#[test]
fn image_reference_of_a_tty_spec_is_read_from_the_header_alone() {
    let encoded = spec(true).encode().unwrap();
    let (kind, refs) = IndexEnvelope::parse_refs(&encoded).unwrap();
    assert_eq!(kind, IndexKind::Spec);
    assert_eq!(refs, vec![hash_data(b"image")]);
}

#[test]
fn every_spec_has_one_encoding() {
    let plain = spec(false).to_envelope().unwrap();
    let tty = spec(true).to_envelope().unwrap();

    let mut v1_with_flags = plain.clone();
    v1_with_flags.payload.extend_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&v1_with_flags),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut v2_without_flags = plain.clone();
    v2_without_flags.payload[0..2].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&v2_without_flags),
        Err(BlobError::BufferTooShort { .. })
    ));

    for flags in [0u32, 2, 3, 0x8000_0001] {
        let mut bad = tty.clone();
        let at = bad.payload.len() - 4;
        bad.payload[at..].copy_from_slice(&flags.to_le_bytes());
        assert!(
            matches!(
                ColdBootSpec::from_envelope(&bad),
                Err(BlobError::InvalidFormat(_))
            ),
            "flags {flags:#x}"
        );
    }

    let mut trailing = tty.clone();
    trailing.payload.push(0);
    assert!(matches!(
        ColdBootSpec::from_envelope(&trailing),
        Err(BlobError::InvalidFormat(_))
    ));

    let mut v3 = tty;
    v3.payload[0..2].copy_from_slice(&3u16.to_le_bytes());
    assert!(matches!(
        ColdBootSpec::from_envelope(&v3),
        Err(BlobError::UnsupportedVersion { version: 3, .. })
    ));
}
