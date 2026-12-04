use tempfile::TempDir;

pub fn tempdir(label: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rv-i100-forkgc-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

pub fn fill_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in out.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
    out
}
