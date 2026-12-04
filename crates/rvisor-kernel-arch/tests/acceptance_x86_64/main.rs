#![forbid(unsafe_code)]

//! Acceptance and contract tests for x86-64 architecture support and the shared
//! multi-arch ELF/auxv stack seam in `rvisor-kernel-arch`.

mod elf_stack;
mod layout_regs;
mod signal_frame;

pub(crate) fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}
