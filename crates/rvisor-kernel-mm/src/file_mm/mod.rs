#![forbid(unsafe_code)]

//! `FileContent` table operations, extent-backed page cache I/O, reverse-map
//! maintenance, file-backed `mmap`, file page-fault resolution (`SIGBUS` / CoW /
//! copy-up), synchronous `truncate` invalidation, and snapshot write-protection
//! on [`crate::MmManager`].

mod fault;
mod io;
mod lifecycle;
mod mmap;
mod page_in;
mod rmap;
