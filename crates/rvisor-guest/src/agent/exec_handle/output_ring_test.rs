use rvisor_protocol::MAX_EXEC_OUTPUT_BYTES;

use super::{MAX_OUTPUT_BUFFER_BYTES, MIN_OUTPUT_BUFFER_BYTES, OutputRing, clamp_buffer_bytes};

#[test]
fn clamp_buffer_bytes_enforces_default_and_bounds() {
    assert_eq!(clamp_buffer_bytes(0), MAX_EXEC_OUTPUT_BYTES);
    assert_eq!(clamp_buffer_bytes(1), MIN_OUTPUT_BUFFER_BYTES);
    assert_eq!(
        clamp_buffer_bytes((MIN_OUTPUT_BUFFER_BYTES - 1) as u32),
        MIN_OUTPUT_BUFFER_BYTES
    );
    assert_eq!(
        clamp_buffer_bytes(MIN_OUTPUT_BUFFER_BYTES as u32),
        MIN_OUTPUT_BUFFER_BYTES
    );
    assert_eq!(clamp_buffer_bytes(65_536), 65_536);
    assert_eq!(
        clamp_buffer_bytes(MAX_OUTPUT_BUFFER_BYTES as u32),
        MAX_OUTPUT_BUFFER_BYTES
    );
    assert_eq!(clamp_buffer_bytes(u32::MAX), MAX_OUTPUT_BUFFER_BYTES);
}

#[test]
fn empty_ring_reads_empty_at_any_offset() {
    let ring = OutputRing::new(16);
    assert_eq!(ring.total_written(), 0);
    assert_eq!(ring.base_offset(), 0);
    assert_eq!(ring.read_from(0, 64), (0, Vec::new(), 0));
    assert_eq!(ring.read_from(10, 64), (10, Vec::new(), 10));
}

#[test]
fn push_and_incremental_partial_reads() {
    let mut ring = OutputRing::new(32);
    assert_eq!(ring.push(b"hello "), 0);
    assert_eq!(ring.push(b"world!"), 6);
    assert_eq!(ring.total_written(), 12);
    assert_eq!(ring.base_offset(), 0);

    let (start, data, next) = ring.read_from(0, 5);
    assert_eq!((start, data.as_slice(), next), (0, b"hello".as_slice(), 5));

    let (start, data, next) = ring.read_from(next, 4);
    assert_eq!((start, data.as_slice(), next), (5, b" wor".as_slice(), 9));

    let (start, data, next) = ring.read_from(next, 100);
    assert_eq!((start, data.as_slice(), next), (9, b"ld!".as_slice(), 12));

    // Reading at or past exact end returns empty at requested offset.
    assert_eq!(ring.read_from(12, 10), (12, Vec::new(), 12));
    assert_eq!(ring.read_from(99, 10), (99, Vec::new(), 99));
}

#[test]
fn eviction_and_wraparound_advances_base_offset() {
    let mut ring = OutputRing::new(8);
    assert_eq!(ring.push(b"abcd"), 0);
    assert_eq!(ring.push(b"efgh"), 4);
    assert_eq!(ring.base_offset(), 0);
    assert_eq!(ring.total_written(), 8);

    // Push 3 more bytes: evicts "abc", retains "defghijk" (offsets 3..11).
    assert_eq!(ring.push(b"ijk"), 8);
    assert_eq!(ring.base_offset(), 3);
    assert_eq!(ring.total_written(), 11);

    // Requesting offset 0 clamps to base_offset 3.
    let (start, data, next) = ring.read_from(0, 32);
    assert_eq!(
        (start, data.as_slice(), next),
        (3, b"defghijk".as_slice(), 11)
    );

    // Requesting exact base_offset 3 succeeds without skipping.
    let (start, data, next) = ring.read_from(3, 4);
    assert_eq!((start, data.as_slice(), next), (3, b"defg".as_slice(), 7));

    // Requesting across the VecDeque wraparound boundary returns contiguous bytes.
    let (start, data, next) = ring.read_from(6, 5);
    assert_eq!((start, data.as_slice(), next), (6, b"ghijk".as_slice(), 11));
}

#[test]
fn single_push_larger_than_capacity_retains_tail() {
    let mut ring = OutputRing::new(4);
    assert_eq!(ring.push(b"ab"), 0);
    assert_eq!(ring.push(b"0123456789"), 2);
    assert_eq!(ring.total_written(), 12);
    assert_eq!(ring.base_offset(), 8);

    let (start, data, next) = ring.read_from(0, 16);
    assert_eq!((start, data.as_slice(), next), (8, b"6789".as_slice(), 12));
}

#[test]
fn single_push_equal_to_capacity_replaces_buffer() {
    let mut ring = OutputRing::new(4);
    assert_eq!(ring.push(b"ab"), 0);
    assert_eq!(ring.push(b"wxyz"), 2);
    assert_eq!(ring.total_written(), 6);
    assert_eq!(ring.base_offset(), 2);

    let (start, data, next) = ring.read_from(2, 4);
    assert_eq!((start, data.as_slice(), next), (2, b"wxyz".as_slice(), 6));
}

#[test]
fn zero_max_bytes_and_empty_push_behave_cleanly() {
    let mut ring = OutputRing::new(8);
    assert_eq!(ring.push(b""), 0);
    assert_eq!(ring.push(b"hello"), 0);
    assert_eq!(ring.push(b""), 5);
    assert_eq!(ring.read_from(2, 0), (2, Vec::new(), 2));
    assert_eq!(ring.read_from(5, 0), (5, Vec::new(), 5));
}
