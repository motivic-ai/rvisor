use super::*;
use crate::tiered::MemoryStore;

#[test]
fn finish_packed_empty_packer() {
    let store = MemoryStore::new();
    let packer = ExtentPacker::new(&store, 16).expect("valid cap");
    let packed = packer.finish_packed().expect("finish_packed");
    assert!(packed.is_empty());
    assert_eq!(packed.len(), 0);
    assert!(packed.blobs().is_empty());
    assert_eq!(packed.heap_bytes(), 0);
    assert!(packed.into_vec_of_vecs().is_empty());
}

#[test]
fn finish_packed_matches_finish_across_run_patterns() {
    let cap = 16usize;
    let exact_cap = vec![0xAAu8; cap];
    let multi_exact = (0u8..(cap * 2) as u8).collect::<Vec<_>>();
    let multi_rem_a = (0u8..(cap * 2 + 5) as u8).collect::<Vec<_>>();
    let multi_rem_b = (0u8..(cap + 3) as u8).collect::<Vec<_>>();

    let inputs: Vec<&[u8]> = vec![
        b"",
        b"hello",
        b"world",
        b"1234567890",
        &exact_cap,
        b"",
        &multi_exact,
        &multi_rem_a,
        b"tail",
        b"",
        &multi_rem_b,
    ];

    let store_packed = MemoryStore::new();
    let mut packer_packed = ExtentPacker::new(&store_packed, cap).expect("valid cap");
    for (expected_idx, input) in inputs.iter().enumerate() {
        let idx = packer_packed.push(input).expect("push packed");
        assert_eq!(idx, expected_idx);
    }
    let packed = packer_packed.finish_packed().expect("finish_packed");

    let store_legacy = MemoryStore::new();
    let mut packer_legacy = ExtentPacker::new(&store_legacy, cap).expect("valid cap");
    for input in &inputs {
        packer_legacy.push(input).expect("push legacy");
    }
    let legacy = packer_legacy.finish().expect("finish");

    assert!(!packed.is_empty());
    assert_eq!(packed.len(), inputs.len());
    assert_eq!(packed.len(), legacy.len());
    assert!(packed.heap_bytes() > 0);

    for (i, input) in inputs.iter().enumerate() {
        let compact_slices = packed.run_slices(i);
        let expanded: Vec<BlobSlice> = compact_slices
            .iter()
            .map(|s| BlobSlice {
                blob_id: packed.blobs()[s.blob_index as usize],
                offset: s.offset,
                len: s.len,
            })
            .collect();
        assert_eq!(expanded, legacy[i], "run {i} slices mismatch");

        let mut reconstructed = Vec::new();
        for s in compact_slices {
            let blob_id = packed.blobs()[s.blob_index as usize];
            let raw = store_packed.get(&blob_id).expect("stored blob");
            let start = s.offset as usize;
            let end = start + s.len as usize;
            reconstructed.extend_from_slice(&raw[start..end]);
        }
        assert_eq!(reconstructed.as_slice(), *input, "run {i} payload mismatch");
    }

    assert_eq!(packed.into_vec_of_vecs(), legacy);
}
