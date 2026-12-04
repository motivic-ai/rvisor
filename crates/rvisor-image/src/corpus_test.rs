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
