//! Virtio block device (virtio 1.2, section 5.2; device ID 2).
//!
//! Each notification processes a bounded number of requests and data bytes before yielding so a
//! dedicated device thread does not hold the transport lock indefinitely. Requests are treated as
//! two byte streams (device-readable header plus optional write payload, device-writable read
//! payload plus trailing status byte) independent of descriptor boundaries, copied through a fixed
//! 64 KiB scratch buffer.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use crate::device::{Interrupt, VirtioDevice, read_config_slice};
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::queue::{Buffer, DescriptorChain, MAX_QUEUE_SIZE, Queue};

/// Virtio device type ID for a block device (`VIRTIO_ID_BLOCK`).
pub const VIRTIO_ID_BLOCK: u32 = 2;

/// Logical sector size in bytes.
pub const SECTOR_SIZE: u64 = 512;

/// Minimum supported block virtqueue size so `seg_max = queue_size - 2` is positive and a
/// three-descriptor request (header, data, status) fits.
pub const MIN_QUEUE_SIZE: u16 = 4;

/// Feature bit 2: maximum number of segments in a request is reported in `seg_max`.
pub const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;

/// Feature bit 5: device is read-only.
pub const VIRTIO_BLK_F_RO: u64 = 1 << 5;

/// Feature bit 9: cache flush command (`VIRTIO_BLK_T_FLUSH`) is supported.
pub const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

/// Request type: read sectors from device (`VIRTIO_BLK_T_IN`).
pub const VIRTIO_BLK_T_IN: u32 = 0;

/// Request type: write sectors to device (`VIRTIO_BLK_T_OUT`).
pub const VIRTIO_BLK_T_OUT: u32 = 1;

/// Request type: flush volatile write cache (`VIRTIO_BLK_T_FLUSH`).
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;

/// Request type: get 20-byte ASCII device identifier (`VIRTIO_BLK_T_GET_ID`).
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

/// Request completion status: success (`VIRTIO_BLK_S_OK`).
pub const VIRTIO_BLK_S_OK: u8 = 0;

/// Request completion status: device or driver I/O error (`VIRTIO_BLK_S_IOERR`).
pub const VIRTIO_BLK_S_IOERR: u8 = 1;

/// Request completion status: unsupported request type (`VIRTIO_BLK_S_UNSUPP`).
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// Length in bytes of the `VIRTIO_BLK_T_GET_ID` identifier (`VIRTIO_BLK_ID_BYTES`).
pub const VIRTIO_BLK_ID_BYTES: usize = 20;

/// Fixed 20-byte zero-padded identifier returned by `VIRTIO_BLK_T_GET_ID`.
pub const BLOCK_DEVICE_ID: [u8; VIRTIO_BLK_ID_BYTES] = *b"rvisor-vivid-blk\0\0\0\0";

/// Byte length of the leading `virtio_blk_outhdr` request header.
pub const REQUEST_HEADER_LEN: u64 = 16;

/// Byte length of the trailing request status byte.
pub const STATUS_LEN: u64 = 1;

/// Maximum data payload accepted in a single block request (8 MiB).
pub const MAX_DATA_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum total device-readable bytes accepted in one chain (16-byte header + 8 MiB data).
pub const MAX_READABLE_BYTES: u64 = REQUEST_HEADER_LEN + MAX_DATA_BYTES;

/// Maximum total device-writable bytes accepted in one chain (8 MiB data + 1-byte status).
pub const MAX_WRITABLE_BYTES: u64 = MAX_DATA_BYTES + STATUS_LEN;

/// Size of the fixed scratch buffer used for block I/O copies (64 KiB).
pub const SCRATCH_SIZE: usize = 64 * 1024;

/// Maximum number of descriptor chains processed in one [`VirtioDevice::queue_notify`] call.
pub const MAX_REQUESTS_PER_NOTIFY: usize = 16;

/// Soft host I/O byte budget per [`VirtioDevice::queue_notify`] call (1 MiB).
///
/// Once the cumulative data bytes transferred by completed requests in one call reach or exceed
/// this limit, no further chains are popped until the next pass. Any chain already popped is
/// always completed in full, so a single call transfers at most
/// `(MAX_BYTES_PER_NOTIFY - SECTOR_SIZE) + MAX_DATA_BYTES` data bytes across at most
/// [`MAX_REQUESTS_PER_NOTIFY`] requests.
pub const MAX_BYTES_PER_NOTIFY: u64 = 1024 * 1024;

/// Storage backend for a virtio [`Block`] device.
pub trait BlockBackend: Send {
    /// Returns the total length of the backing store in bytes.
    fn len(&self) -> u64;

    /// Returns `true` if the backing store has zero length.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reads `buf.len()` bytes starting at byte `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Writes all of `buf` starting at byte `offset`.
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Flushes prior writes to durable storage.
    fn flush(&self) -> io::Result<()>;
}

impl<B: BlockBackend + ?Sized> BlockBackend for Box<B> {
    fn len(&self) -> u64 {
        (**self).len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        (**self).write_at(offset, buf)
    }

    fn flush(&self) -> io::Result<()> {
        (**self).flush()
    }
}

/// [`BlockBackend`] backed by a host [`File`] using positional reads/writes and `sync_data`.
pub struct FileBlockBackend {
    file: File,
    len: u64,
}

impl FileBlockBackend {
    /// Wraps an open [`File`], recording its byte length from file metadata.
    pub fn new(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }

    /// Returns a shared reference to the underlying [`File`].
    #[inline]
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Consumes this backend and returns the underlying [`File`].
    #[inline]
    pub fn into_inner(self) -> File {
        self.file
    }
}

impl BlockBackend for FileBlockBackend {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.write_all_at(buf, offset)
    }

    fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }
}

/// Virtio block device (device type 2, single request queue).
pub struct Block<B: BlockBackend> {
    backend: B,
    disk_bytes: u64,
    read_only: bool,
    queue_max_sizes: [u16; 1],
    config_head: [u8; 16],
    scratch: Box<[u8]>,
}

impl<B: BlockBackend> Block<B> {
    /// Creates a new virtio block device backed by `backend`.
    ///
    /// Refuses a backend whose length is not a multiple of [`SECTOR_SIZE`] (512 bytes) or a
    /// `queue_size` that is not a power of two in `MIN_QUEUE_SIZE..=MAX_QUEUE_SIZE`.
    pub fn new(backend: B, read_only: bool, queue_size: u16) -> Result<Self, Error> {
        if queue_size < MIN_QUEUE_SIZE
            || !queue_size.is_power_of_two()
            || queue_size > MAX_QUEUE_SIZE
        {
            return Err(Error::InvalidQueueSize(u32::from(queue_size)));
        }
        let disk_bytes = backend.len();
        if !disk_bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(Error::Device(
                "block backend length is not a multiple of 512 bytes",
            ));
        }
        let capacity_sectors = disk_bytes / SECTOR_SIZE;
        let seg_max = u32::from(queue_size - 2);
        // Layout of `struct virtio_blk_config` (linux/virtio_blk.h):
        //   0..8:  __virtio64 capacity
        //   8..12: __virtio32 size_max (0)
        //  12..16: __virtio32 seg_max
        //  16..96: remaining fields (all zero)
        let mut config_head = [0u8; 16];
        config_head[0..8].copy_from_slice(&capacity_sectors.to_le_bytes());
        config_head[12..16].copy_from_slice(&seg_max.to_le_bytes());

        Ok(Self {
            backend,
            disk_bytes,
            read_only,
            queue_max_sizes: [queue_size],
            config_head,
            scratch: vec![0u8; SCRATCH_SIZE].into_boxed_slice(),
        })
    }

    #[inline]
    pub(crate) fn capacity_sectors(&self) -> u64 {
        self.disk_bytes / SECTOR_SIZE
    }

    #[inline]
    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[inline]
    pub(crate) fn queue_size(&self) -> u16 {
        self.queue_max_sizes[0]
    }
}

impl<B: BlockBackend> VirtioDevice for Block<B> {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        if self.read_only {
            VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_RO
        } else {
            VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH
        }
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_slice(&self.config_head, offset, data);
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, _features: u64) -> Result<(), Error> {
        Ok(())
    }

    /// Pops at most `min(q.size(), MAX_REQUESTS_PER_NOTIFY)` chains and stops popping once
    /// cumulative transferred data bytes reach `MAX_BYTES_PER_NOTIFY`.
    fn queue_notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        if queue != 0 {
            return Ok(false);
        }
        let Some(q) = queues.get_mut(0) else {
            return Ok(false);
        };
        if !q.is_ready() {
            return Ok(false);
        }
        let mut pushed = false;
        let max_requests = usize::from(q.size()).min(MAX_REQUESTS_PER_NOTIFY);
        let mut requests = 0usize;
        let mut io_bytes = 0u64;
        let mut hit_budget = false;
        loop {
            if requests >= max_requests || io_bytes >= MAX_BYTES_PER_NOTIFY {
                hit_budget = true;
                break;
            }
            let Some(chain) = q.pop(mem, MAX_READABLE_BYTES, MAX_WRITABLE_BYTES)? else {
                break;
            };
            let (used_len, transferred) = handle_request(
                &self.backend,
                self.disk_bytes,
                self.read_only,
                &chain,
                mem,
                &mut self.scratch,
            )?;
            q.push_used(mem, chain.head, used_len)?;
            pushed = true;
            requests += 1;
            io_bytes = io_bytes.saturating_add(transferred);
        }
        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        let more = hit_budget && q.has_available(mem)?;
        Ok(more)
    }

    fn reset(&mut self) {}
}

struct ReadStream<'a> {
    bufs: &'a [Buffer],
    index: usize,
    offset: u32,
    remaining: u64,
}

impl<'a> ReadStream<'a> {
    fn new(bufs: &'a [Buffer]) -> Result<Self, Error> {
        let mut remaining: u64 = 0;
        for buf in bufs {
            remaining = remaining
                .checked_add(u64::from(buf.len))
                .ok_or(Error::Device("block readable stream length overflow"))?;
        }
        Ok(Self {
            bufs,
            index: 0,
            offset: 0,
            remaining,
        })
    }

    #[inline]
    fn remaining(&self) -> u64 {
        self.remaining
    }

    fn read_exact(&mut self, mem: &GuestMemory, mut dst: &mut [u8]) -> Result<(), Error> {
        let needed =
            u64::try_from(dst.len()).map_err(|_| Error::Device("block read length overflow"))?;
        if needed > self.remaining {
            return Err(Error::Device("unexpected end of block readable stream"));
        }
        while !dst.is_empty() {
            let Some(buf) = self.bufs.get(self.index) else {
                return Err(Error::Device("unexpected end of block readable stream"));
            };
            let avail = buf.len.saturating_sub(self.offset);
            if avail == 0 {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let take = usize::try_from(avail).unwrap_or(usize::MAX).min(dst.len());
            let src_addr =
                buf.addr
                    .checked_add(u64::from(self.offset))
                    .ok_or(Error::AddressOverflow {
                        addr: buf.addr.0,
                        len: u64::from(self.offset),
                    })?;
            let Some((head, tail)) = dst.split_at_mut_checked(take) else {
                return Err(Error::Device("block read slice split out of bounds"));
            };
            mem.read(src_addr, head)?;
            dst = tail;
            let take_u32 =
                u32::try_from(take).map_err(|_| Error::Device("block read offset overflow"))?;
            self.offset = self
                .offset
                .checked_add(take_u32)
                .ok_or(Error::Device("block read offset overflow"))?;
            self.remaining = self.remaining.saturating_sub(take as u64);
            if self.offset >= buf.len {
                self.index += 1;
                self.offset = 0;
            }
        }
        Ok(())
    }
}

struct WriteStream<'a> {
    bufs: &'a [Buffer],
    index: usize,
    offset: u32,
    data_remaining: u64,
    status_addr: GuestAddress,
}

impl<'a> WriteStream<'a> {
    fn new(bufs: &'a [Buffer]) -> Result<Self, Error> {
        let mut total: u64 = 0;
        for buf in bufs {
            total = total
                .checked_add(u64::from(buf.len))
                .ok_or(Error::Device("block writable stream length overflow"))?;
        }
        let Some(last) = bufs.last() else {
            return Err(Error::Device("block request missing writable status byte"));
        };
        let last_offset = u64::from(
            last.len
                .checked_sub(1)
                .ok_or(Error::Device("block writable buffer has zero length"))?,
        );
        let status_addr = last
            .addr
            .checked_add(last_offset)
            .ok_or(Error::AddressOverflow {
                addr: last.addr.0,
                len: last_offset,
            })?;
        let data_remaining = total
            .checked_sub(STATUS_LEN)
            .ok_or(Error::Device("block request missing writable status byte"))?;
        Ok(Self {
            bufs,
            index: 0,
            offset: 0,
            data_remaining,
            status_addr,
        })
    }

    #[inline]
    fn data_remaining(&self) -> u64 {
        self.data_remaining
    }

    fn write_all(&mut self, mem: &GuestMemory, mut src: &[u8]) -> Result<(), Error> {
        let len =
            u64::try_from(src.len()).map_err(|_| Error::Device("block write length overflow"))?;
        if len > self.data_remaining {
            return Err(Error::Device("block write exceeds writable data stream"));
        }
        while !src.is_empty() {
            let Some(buf) = self.bufs.get(self.index) else {
                return Err(Error::Device("unexpected end of block writable stream"));
            };
            let avail = buf.len.saturating_sub(self.offset);
            if avail == 0 {
                self.index += 1;
                self.offset = 0;
                continue;
            }
            let take = usize::try_from(avail).unwrap_or(usize::MAX).min(src.len());
            let dst_addr =
                buf.addr
                    .checked_add(u64::from(self.offset))
                    .ok_or(Error::AddressOverflow {
                        addr: buf.addr.0,
                        len: u64::from(self.offset),
                    })?;
            let Some((head, tail)) = src.split_at_checked(take) else {
                return Err(Error::Device("block write slice split out of bounds"));
            };
            mem.write(dst_addr, head)?;
            src = tail;
            let take_u32 =
                u32::try_from(take).map_err(|_| Error::Device("block write offset overflow"))?;
            self.offset = self
                .offset
                .checked_add(take_u32)
                .ok_or(Error::Device("block write offset overflow"))?;
            self.data_remaining = self.data_remaining.saturating_sub(take as u64);
            if self.offset >= buf.len {
                self.index += 1;
                self.offset = 0;
            }
        }
        Ok(())
    }

    fn write_status(&self, mem: &GuestMemory, status: u8) -> Result<(), Error> {
        mem.write(self.status_addr, &[status])
    }
}

fn validate_range(disk_bytes: u64, sector: u64, len: u64) -> Option<u64> {
    if len == 0 || !len.is_multiple_of(SECTOR_SIZE) {
        return None;
    }
    let offset = sector.checked_mul(SECTOR_SIZE)?;
    let end = offset.checked_add(len)?;
    if end > disk_bytes {
        return None;
    }
    Some(offset)
}

fn handle_request<B: BlockBackend>(
    backend: &B,
    disk_bytes: u64,
    read_only: bool,
    chain: &DescriptorChain,
    mem: &GuestMemory,
    scratch: &mut [u8],
) -> Result<(u32, u64), Error> {
    let mut reader = ReadStream::new(&chain.readable)?;
    if reader.remaining() < REQUEST_HEADER_LEN {
        return Err(Error::Device("block request header shorter than 16 bytes"));
    }
    let mut writer = WriteStream::new(&chain.writable)?;

    // Copy the 16-byte virtio_blk_outhdr out of guest RAM once before validating.
    let mut hdr = [0u8; 16];
    reader.read_exact(mem, &mut hdr)?;
    let req_type = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let _reserved = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let sector = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);

    let (status, data_written, io_bytes) = match req_type {
        VIRTIO_BLK_T_IN => {
            let data_len = writer.data_remaining();
            if reader.remaining() != 0 {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            } else if let Some(start_offset) = validate_range(disk_bytes, sector, data_len) {
                let (st, done) =
                    execute_read(backend, start_offset, data_len, &mut writer, mem, scratch)?;
                (st, done, done)
            } else {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            }
        }
        VIRTIO_BLK_T_OUT => {
            let data_len = reader.remaining();
            if read_only || writer.data_remaining() != 0 {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            } else if let Some(start_offset) = validate_range(disk_bytes, sector, data_len) {
                let (st, done) =
                    execute_write(backend, start_offset, data_len, &mut reader, mem, scratch)?;
                (st, 0, done)
            } else {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            }
        }
        VIRTIO_BLK_T_FLUSH => {
            if reader.remaining() != 0 || writer.data_remaining() != 0 {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            } else if read_only || backend.flush().is_ok() {
                (VIRTIO_BLK_S_OK, 0, 0)
            } else {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            }
        }
        VIRTIO_BLK_T_GET_ID => {
            if reader.remaining() != 0 || writer.data_remaining() != VIRTIO_BLK_ID_BYTES as u64 {
                (VIRTIO_BLK_S_IOERR, 0, 0)
            } else {
                writer.write_all(mem, &BLOCK_DEVICE_ID)?;
                (VIRTIO_BLK_S_OK, VIRTIO_BLK_ID_BYTES as u64, 0)
            }
        }
        _ => (VIRTIO_BLK_S_UNSUPP, 0, 0),
    };

    writer.write_status(mem, status)?;
    let total_written = data_written
        .checked_add(STATUS_LEN)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or(Error::Device("block response length overflow"))?;
    Ok((total_written, io_bytes))
}

fn execute_read<B: BlockBackend>(
    backend: &B,
    start_offset: u64,
    data_len: u64,
    writer: &mut WriteStream<'_>,
    mem: &GuestMemory,
    scratch: &mut [u8],
) -> Result<(u8, u64), Error> {
    let mut done: u64 = 0;
    while done < data_len {
        let remaining = data_len - done;
        let chunk_len = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(scratch.len());
        let Some(chunk) = scratch.get_mut(..chunk_len) else {
            return Err(Error::Device("block scratch slice out of bounds"));
        };
        let disk_offset = start_offset
            .checked_add(done)
            .ok_or(Error::Device("block read offset overflow"))?;
        if backend.read_at(disk_offset, chunk).is_err() {
            return Ok((VIRTIO_BLK_S_IOERR, done));
        }
        writer.write_all(mem, chunk)?;
        done = done
            .checked_add(chunk_len as u64)
            .ok_or(Error::Device("block read count overflow"))?;
    }
    Ok((VIRTIO_BLK_S_OK, done))
}

fn execute_write<B: BlockBackend>(
    backend: &B,
    start_offset: u64,
    data_len: u64,
    reader: &mut ReadStream<'_>,
    mem: &GuestMemory,
    scratch: &mut [u8],
) -> Result<(u8, u64), Error> {
    let mut done: u64 = 0;
    while done < data_len {
        let remaining = data_len - done;
        let chunk_len = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(scratch.len());
        let Some(chunk) = scratch.get_mut(..chunk_len) else {
            return Err(Error::Device("block scratch slice out of bounds"));
        };
        reader.read_exact(mem, chunk)?;
        let disk_offset = start_offset
            .checked_add(done)
            .ok_or(Error::Device("block write offset overflow"))?;
        if backend.write_at(disk_offset, chunk).is_err() {
            return Ok((VIRTIO_BLK_S_IOERR, done));
        }
        done = done
            .checked_add(chunk_len as u64)
            .ok_or(Error::Device("block write count overflow"))?;
    }
    Ok((VIRTIO_BLK_S_OK, done))
}

#[cfg(test)]
#[path = "block_test.rs"]
mod tests;
