use super::*;

#[test]
fn ring_keeps_the_last_mebibyte_with_absolute_offsets() {
    let console = Console::new();
    console.push(b"hello");
    assert_eq!(console.read(0, 100), (0, b"hello".to_vec()));
    assert_eq!(console.read(3, 1), (3, b"l".to_vec()));
    assert_eq!(console.read(99, 100), (5, Vec::new()));

    let chunk: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    for _ in 0..5 {
        console.push(&chunk);
    }
    let end = 5 + 5 * chunk.len() as u64;
    let start = end - RING_BYTES as u64;
    let (from, data) = console.read(0, usize::MAX);
    assert_eq!(from, start);
    assert_eq!(data.len(), RING_BYTES);
    assert_eq!(data[0], chunk[((start - 5) % chunk.len() as u64) as usize]);
    assert_eq!(console.held_bytes(), RING_BYTES);
    assert!(console.lock().ring.capacity() <= RING_BYTES);

    console.push(&vec![7u8; RING_BYTES + 10]);
    let (from, data) = console.read(0, usize::MAX);
    assert_eq!(from, end + 10);
    assert!(data.iter().all(|b| *b == 7));
}

#[test]
fn output_after_exit_is_not_recorded() {
    let console = Console::new();
    console.push(b"a");
    console.lock().exit = Some((ExitReason::Exited, 0));
    console.push(b"b");
    assert_eq!(console.read(0, 10), (0, b"a".to_vec()));
}
