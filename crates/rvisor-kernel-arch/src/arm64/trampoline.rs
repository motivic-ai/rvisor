//! arm64 (`aarch64`) signal-return trampoline machine code and fixed Rule H2 page builder.
//!
//! When a guest signal handler is installed without `SA_RESTORER`, the kernel
//! places [`ARM64_LAYOUT.sigreturn_trampoline_addr`] in `x30` (the link register).
//! Returning from the handler executes:
//!
//! ```asm
//! mov x8, #139    // 0xd2801168 (SYS_rt_sigreturn)
//! svc #0          // 0xd4000001
//! ```
//!
//! All remaining bytes of the 4 KiB read+execute page are zero (`0x00000000`,
//! architecturally `UDF #0` on AArch64), which traps with `SIGILL` if ever reached.

use crate::arm64::{ARM64_LAYOUT, PAGE_SIZE, syscall};

/// AArch64 machine encoding of `mov x8, #139` (`movz x8, #139`, `SYS_rt_sigreturn`).
pub const MOV_X8_RT_SIGRETURN_INSN: u32 = 0xd280_1168;

/// AArch64 machine encoding of `svc #0`.
pub const SVC_0_INSN: u32 = 0xd400_0001;

/// Instruction words forming the arm64 `rt_sigreturn` trampoline.
pub const SIGRETURN_TRAMPOLINE_INSNS: [u32; 2] = [MOV_X8_RT_SIGRETURN_INSN, SVC_0_INSN];

/// Length in bytes of the arm64 signal-return trampoline.
pub const SIGRETURN_TRAMPOLINE_LEN: usize = 8;

/// Little-endian machine-code bytes for `mov x8, #139; svc #0`.
pub const SIGRETURN_TRAMPOLINE_BYTES: [u8; SIGRETURN_TRAMPOLINE_LEN] = [
    0x68, 0x11, 0x80, 0xd2, // mov x8, #139 (0xd2801168 LE)
    0x01, 0x00, 0x00, 0xd4, // svc #0       (0xd4000001 LE)
];

/// Byte offset of [`ARM64_LAYOUT.sigreturn_trampoline_addr`] within
/// [`ARM64_LAYOUT.sigreturn_trampoline_page`].
pub const SIGRETURN_TRAMPOLINE_OFFSET: usize =
    (ARM64_LAYOUT.sigreturn_trampoline_addr - ARM64_LAYOUT.sigreturn_trampoline_page) as usize;

const _: () = {
    let mov_bytes = MOV_X8_RT_SIGRETURN_INSN.to_le_bytes();
    let svc_bytes = SVC_0_INSN.to_le_bytes();
    assert!(SIGRETURN_TRAMPOLINE_BYTES[0] == mov_bytes[0]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[1] == mov_bytes[1]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[2] == mov_bytes[2]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[3] == mov_bytes[3]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[4] == svc_bytes[0]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[5] == svc_bytes[1]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[6] == svc_bytes[2]);
    assert!(SIGRETURN_TRAMPOLINE_BYTES[7] == svc_bytes[3]);
    assert!(((MOV_X8_RT_SIGRETURN_INSN >> 5) & 0xFFFF) as u64 == syscall::SYS_RT_SIGRETURN);
    assert!(ARM64_LAYOUT.sigreturn_trampoline_addr >= ARM64_LAYOUT.sigreturn_trampoline_page);
    assert!(SIGRETURN_TRAMPOLINE_OFFSET + SIGRETURN_TRAMPOLINE_LEN <= PAGE_SIZE as usize);
    assert!(SIGRETURN_TRAMPOLINE_OFFSET.is_multiple_of(4));
};

/// Materialize the 4 KiB read+execute signal-return trampoline page mapped at
/// [`ARM64_LAYOUT.sigreturn_trampoline_page`].
pub const fn sigreturn_trampoline_page() -> [u8; PAGE_SIZE as usize] {
    let mut page = [0u8; PAGE_SIZE as usize];
    let mut i = 0;
    while i < SIGRETURN_TRAMPOLINE_LEN {
        page[SIGRETURN_TRAMPOLINE_OFFSET + i] = SIGRETURN_TRAMPOLINE_BYTES[i];
        i += 1;
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Arch;
    use crate::arm64::Arm64;

    #[test]
    fn trampoline_bytes_and_page_match_arm64_rt_sigreturn() {
        assert_eq!(Arm64::SIGRETURN_TRAMPOLINE, &SIGRETURN_TRAMPOLINE_BYTES);
        assert_eq!(SIGRETURN_TRAMPOLINE_BYTES.len(), 8);

        let w0 = u32::from_le_bytes(SIGRETURN_TRAMPOLINE_BYTES[0..4].try_into().unwrap());
        let w1 = u32::from_le_bytes(SIGRETURN_TRAMPOLINE_BYTES[4..8].try_into().unwrap());
        assert_eq!(w0, 0xd280_1168);
        assert_eq!(w1, 0xd400_0001);
        assert_eq!(((w0 >> 5) & 0xFFFF) as u64, syscall::SYS_RT_SIGRETURN);
        assert_eq!(w0 & 0x1F, 8); // destination register x8

        let page = sigreturn_trampoline_page();
        assert_eq!(page.len(), PAGE_SIZE as usize);
        assert_eq!(
            &page[SIGRETURN_TRAMPOLINE_OFFSET..SIGRETURN_TRAMPOLINE_OFFSET + 8],
            &SIGRETURN_TRAMPOLINE_BYTES
        );
        assert!(page[..SIGRETURN_TRAMPOLINE_OFFSET].iter().all(|&b| b == 0));
        assert!(
            page[SIGRETURN_TRAMPOLINE_OFFSET + 8..]
                .iter()
                .all(|&b| b == 0)
        );
    }
}
