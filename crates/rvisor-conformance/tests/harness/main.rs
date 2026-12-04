#![forbid(unsafe_code)]

//! Fast, CI-safe unit and integration tests for `rvisor-conformance`.
//!
//! Zero dependence on a local gVisor checkout or external network access.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::path::Path;

use rvisor_conformance::elf::{ELFCLASS64, ELFDATA2LSB, ET_EXEC, PT_INTERP};

mod matrix;
mod multi_platform;
mod parsers;
mod runners;

/// Construct a minimal synthetic ELF64 binary in memory with given machine and
/// program header types (`PT_LOAD`, `PT_INTERP`, `PT_DYNAMIC`, etc.).
pub(crate) fn make_synthetic_elf64(machine: u16, ph_types: &[u32]) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phent_size = 56usize;
    let interp_str = b"/lib64/ld-linux-x86-64.so.2\0";
    let ph_table_size = ph_types.len() * phent_size;
    let interp_off = ehdr_size + ph_table_size;
    let total = interp_off + interp_str.len();
    let mut buf = vec![0u8; total];

    // ELF header
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = ELFCLASS64;
    buf[5] = ELFDATA2LSB;
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
    buf[18..20].copy_from_slice(&machine.to_le_bytes());
    buf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes()); // e_phoff
    buf[54..56].copy_from_slice(&(phent_size as u16).to_le_bytes()); // e_phentsize
    buf[56..58].copy_from_slice(&(ph_types.len() as u16).to_le_bytes()); // e_phnum

    for (i, &p_type) in ph_types.iter().enumerate() {
        let off = ehdr_size + i * phent_size;
        buf[off..off + 4].copy_from_slice(&p_type.to_le_bytes());
        if p_type == PT_INTERP {
            buf[off + 8..off + 16].copy_from_slice(&(interp_off as u64).to_le_bytes());
            buf[off + 32..off + 40].copy_from_slice(&(interp_str.len() as u64).to_le_bytes());
        }
    }
    buf[interp_off..interp_off + interp_str.len()].copy_from_slice(interp_str);
    buf
}

#[cfg(unix)]
pub(crate) fn write_exec_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}
