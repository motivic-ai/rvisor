use std::fs::File;
use std::io::{BufReader, ErrorKind, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::Path;

use rvisor_protocol::LeaderTerm;

use super::{
    DATA_WAL_MAGIC, DATA_WAL_VERSION, DataLogEntry, MAX_WAL_RECORD_PAYLOAD, REC_KIND_ENTRY,
    WAL_FILE_HEADER_LEN, WAL_RECORD_HEADER_LEN,
};
use crate::error::DataError;
use crate::util::crc32c_update;

pub(super) fn record_crc(kind: u8, index: u64, term: u64, payload: &[u8]) -> u32 {
    let mut header = [0u8; 21];
    header[0] = kind;
    header[1..9].copy_from_slice(&index.to_le_bytes());
    header[9..17].copy_from_slice(&term.to_le_bytes());
    header[17..21].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let crc = crc32c_update(0, &header);
    crc32c_update(crc, payload)
}

pub(super) fn encode_wal_file_header() -> [u8; WAL_FILE_HEADER_LEN] {
    let mut out = [0u8; WAL_FILE_HEADER_LEN];
    out[0..4].copy_from_slice(&DATA_WAL_MAGIC);
    out[4..6].copy_from_slice(&DATA_WAL_VERSION.to_le_bytes());
    out
}

#[inline]
pub(super) fn encode_record_header(
    kind: u8,
    index: u64,
    term: u64,
    payload: &[u8],
) -> [u8; WAL_RECORD_HEADER_LEN] {
    encode_record_header_parts(kind, index, term, &[], payload)
}

#[inline]
pub(super) fn encode_record_header_parts(
    kind: u8,
    index: u64,
    term: u64,
    prefix: &[u8],
    payload: &[u8],
) -> [u8; WAL_RECORD_HEADER_LEN] {
    let mut hdr = [0u8; WAL_RECORD_HEADER_LEN];
    hdr[0] = kind;
    hdr[1..9].copy_from_slice(&index.to_le_bytes());
    hdr[9..17].copy_from_slice(&term.to_le_bytes());
    let total_len = prefix.len() + payload.len();
    hdr[17..21].copy_from_slice(&(total_len as u32).to_le_bytes());
    let mut crc = crc32c_update(0, &hdr[..21]);
    if !prefix.is_empty() {
        crc = crc32c_update(crc, prefix);
    }
    crc = crc32c_update(crc, payload);
    hdr[21..25].copy_from_slice(&crc.to_le_bytes());
    hdr
}

pub(super) fn encode_record_into(
    out: &mut Vec<u8>,
    kind: u8,
    index: u64,
    term: u64,
    payload: &[u8],
) -> Result<(), DataError> {
    if payload.len() > MAX_WAL_RECORD_PAYLOAD {
        return Err(DataError::InvalidArgument(format!(
            "WAL record payload {} exceeds max {MAX_WAL_RECORD_PAYLOAD}",
            payload.len()
        )));
    }
    let hdr = encode_record_header(kind, index, term, payload);
    out.reserve(WAL_RECORD_HEADER_LEN + payload.len());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(payload);
    Ok(())
}

/// Write a 25-byte record header and payload slice using `writev` (zero heap allocation, zero
/// payload memcpy), handling partial writes and `EINTR` safely.
pub(super) fn write_all_vectored_pair(
    file: &mut File,
    hdr: &[u8],
    payload: &[u8],
) -> std::io::Result<()> {
    let mut h_off = 0usize;
    let mut p_off = 0usize;
    while h_off < hdr.len() || p_off < payload.len() {
        let written = if h_off < hdr.len() && p_off < payload.len() {
            let bufs = [IoSlice::new(&hdr[h_off..]), IoSlice::new(&payload[p_off..])];
            file.write_vectored(&bufs)
        } else if h_off < hdr.len() {
            file.write(&hdr[h_off..])
        } else {
            file.write(&payload[p_off..])
        };
        match written {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write WAL record bytes",
                ));
            }
            Ok(n) => {
                let h_rem = hdr.len() - h_off;
                if n <= h_rem {
                    h_off += n;
                } else {
                    h_off = hdr.len();
                    p_off += n - h_rem;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) enum ReadOutcome {
    Full,
    Eof,
    Truncated,
}

pub(super) fn read_exact_or_eof<R: Read>(
    file: &mut R,
    buf: &mut [u8],
) -> Result<ReadOutcome, DataError> {
    let mut off = 0usize;
    while off < buf.len() {
        match file.read(&mut buf[off..]) {
            Ok(0) => {
                return Ok(if off == 0 {
                    ReadOutcome::Eof
                } else {
                    ReadOutcome::Truncated
                });
            }
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(ReadOutcome::Full)
}

pub(super) fn sync_parent_dir(dir: &Path) -> Result<(), DataError> {
    #[cfg(unix)]
    {
        let dir_file = File::open(dir)?;
        dir_file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Read all `REC_KIND_ENTRY` records with `index >= from_index` from `wal_path` starting at
/// `start_offset` (bounded by `max_offset`).
pub(super) fn read_disk_entries_from(
    wal_path: &Path,
    start_offset: u64,
    max_offset: u64,
    from_index: u64,
) -> Result<Vec<DataLogEntry>, DataError> {
    let mut file = File::open(wal_path)?;
    file.seek(SeekFrom::Start(start_offset))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut pos = start_offset;
    let mut rec_hdr = [0u8; WAL_RECORD_HEADER_LEN];
    let mut out = Vec::new();
    while pos < max_offset {
        match read_exact_or_eof(&mut reader, &mut rec_hdr)? {
            ReadOutcome::Full => {}
            ReadOutcome::Eof | ReadOutcome::Truncated => break,
        }
        let kind = rec_hdr[0];
        let index = u64::from_le_bytes(rec_hdr[1..9].try_into().unwrap());
        let rec_term = u64::from_le_bytes(rec_hdr[9..17].try_into().unwrap());
        let payload_len = u32::from_le_bytes(rec_hdr[17..21].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(rec_hdr[21..25].try_into().unwrap());
        let rec_len = (WAL_RECORD_HEADER_LEN + payload_len) as u64;
        if payload_len > MAX_WAL_RECORD_PAYLOAD || pos.saturating_add(rec_len) > max_offset {
            break;
        }
        let mut payload = vec![0u8; payload_len];
        match read_exact_or_eof(&mut reader, &mut payload)? {
            ReadOutcome::Full => {}
            ReadOutcome::Eof | ReadOutcome::Truncated => break,
        }
        let actual_crc = record_crc(kind, index, rec_term, &payload);
        if actual_crc != expected_crc {
            return Err(DataError::InternalError(format!(
                "WAL CRC32C mismatch reading index {index} at offset {pos}"
            )));
        }
        pos += rec_len;
        if kind == REC_KIND_ENTRY && index >= from_index {
            out.push(DataLogEntry {
                index,
                term: LeaderTerm(rec_term),
                payload,
            });
        }
    }
    Ok(out)
}
