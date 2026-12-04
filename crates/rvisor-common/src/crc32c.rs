//! Hardware-accelerated CRC32C (Castagnoli) checksums.

/// Compute the CRC32C checksum of `data`.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    ::crc32c::crc32c(data)
}

/// Extend an existing CRC32C checksum with additional `data`.
#[inline]
pub fn crc32c_append(crc: u32, data: &[u8]) -> u32 {
    ::crc32c::crc32c_append(crc, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn castagnoli_check_vector() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        let first = crc32c(b"1234");
        assert_eq!(crc32c_append(first, b"56789"), 0xe306_9283);
        assert_eq!(crc32c(b""), 0);
    }
}
