#![forbid(unsafe_code)]

//! Architecture signal-return trampoline byte configuration and Rule H2 validation.
//!
//! Every newly created `AddressSpace` maps a shared read-only extent containing
//! these bytes at `layout.sigreturn_trampoline_page` with `Prot::READ | Prot::EXEC`
//! (never writable) so signal handlers installed without `SA_RESTORER` return cleanly
//! through `rt_sigreturn`.

use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind};

use crate::error::MmError;

/// Default AArch64 signal-return trampoline machine code (`8` bytes),
/// sourced directly from `rvisor-kernel-arch` (Package A1):
/// - `mov x8, #139` (`SYS_RT_SIGRETURN` = `139` = `0x8B`): `0xD280_1168` LE
/// - `svc #0`: `0xD400_0001` LE
pub const ARM64_SIGRETURN_TRAMPOLINE: [u8; 8] =
    rvisor_kernel_arch::arm64::trampoline::SIGRETURN_TRAMPOLINE_BYTES;

/// Default x86-64 signal-return trampoline machine code (`9` bytes),
/// sourced directly from `rvisor-kernel-arch`:
/// - `mov $15, %rax` (`__NR_rt_sigreturn` = `15` = `0x0F`): `48 c7 c0 0f 00 00 00`
/// - `syscall`: `0f 05`
pub const X86_64_SIGRETURN_TRAMPOLINE: [u8; 9] =
    rvisor_kernel_arch::x86_64::SIGRETURN_TRAMPOLINE_BYTES;

/// Configuration for the fixed signal-return trampoline page bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum TrampolineConfig {
    /// Use the built-in Linux `rt_sigreturn` instruction sequence for `platform.caps().arch`.
    #[default]
    DefaultForArch,
    /// Inject explicit machine-code bytes (e.g., exported by `rvisor-kernel-arch`).
    Custom(Vec<u8>),
}

/// Resolve the trampoline byte slice for `arch` and validate that it fits inside
/// `layout.sigreturn_trampoline_page` at `layout.sigreturn_trampoline_addr`.
///
/// Returns `(trampoline_bytes, offset_within_trampoline_page)`.
pub fn resolve_and_validate_trampoline(
    arch: ArchKind,
    layout: &AddressSpaceLayout,
    config: &TrampolineConfig,
) -> Result<(Vec<u8>, usize), MmError> {
    let page_size = layout.page_size;
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(MmError::InvalidLayout);
    }
    if !layout.sigreturn_trampoline_page.is_multiple_of(page_size) {
        return Err(MmError::InvalidLayout);
    }
    if !layout
        .vdso_reserved
        .contains_range(layout.sigreturn_trampoline_page, page_size)
    {
        return Err(MmError::InvalidLayout);
    }
    if layout.is_user_mappable(layout.sigreturn_trampoline_page, page_size) {
        return Err(MmError::InvalidLayout);
    }

    let bytes = match config {
        TrampolineConfig::DefaultForArch => match arch {
            ArchKind::Arm64 => ARM64_SIGRETURN_TRAMPOLINE.to_vec(),
            ArchKind::X86_64 => X86_64_SIGRETURN_TRAMPOLINE.to_vec(),
        },
        TrampolineConfig::Custom(custom) => custom.clone(),
    };

    if bytes.is_empty() {
        return Err(MmError::InvalidLayout);
    }

    let offset = layout
        .sigreturn_trampoline_addr
        .checked_sub(layout.sigreturn_trampoline_page)
        .ok_or(MmError::InvalidLayout)?;
    let end_off = offset
        .checked_add(bytes.len() as u64)
        .ok_or(MmError::InvalidLayout)?;
    if end_off > page_size {
        return Err(MmError::InvalidLayout);
    }

    Ok((bytes, offset as usize))
}
