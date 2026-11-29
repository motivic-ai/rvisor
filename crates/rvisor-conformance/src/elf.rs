#![forbid(unsafe_code)]

//! Pure-Rust ELF header and program-header inspection for verifying that
//! compiled conformance binaries are fully static (zero `PT_INTERP`).

use std::fmt;
use std::fs;
use std::path::Path;

/// Target CPU architecture for conformance builds and ELF verification.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// Detect the current host architecture.
    pub fn host() -> Result<Self, String> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            other => Err(format!("unsupported host architecture `{other}`")),
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "x86_64" | "amd64" => Ok(Self::X86_64),
            "aarch64" | "arm64" => Ok(Self::Aarch64),
            other => Err(format!(
                "unsupported architecture `{other}` (expected `x86_64` or `aarch64`)"
            )),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// Bazel `select_arch` key used in gVisor's BUILD files.
    pub const fn gvisor_select_key(self) -> &'static str {
        match self {
            Self::X86_64 => "amd64",
            Self::Aarch64 => "arm64",
        }
    }

    pub const fn elf_machine(self) -> u16 {
        match self {
            Self::X86_64 => EM_X86_64,
            Self::Aarch64 => EM_AARCH64,
        }
    }
}

impl fmt::Display for Arch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
pub const ELFCLASS32: u8 = 1;
pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const ELFDATA2MSB: u8 = 2;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;

pub const EM_X86_64: u16 = 62;
pub const EM_AARCH64: u16 = 183;

pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;

/// Parsed summary of an ELF binary relevant to static-execution verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElfInfo {
    pub is_64bit: bool,
    pub is_little_endian: bool,
    pub elf_type: u16,
    pub machine: u16,
    pub phnum: u16,
    pub load_segments: usize,
    pub has_pt_interp: bool,
    pub interp: Option<String>,
    pub has_pt_dynamic: bool,
}

impl ElfInfo {
    /// Returns `true` if this is a static ELF executable with zero `PT_INTERP`
    /// program header and at least one `PT_LOAD` segment.
    pub fn is_fully_static(&self) -> bool {
        !self.has_pt_interp && !self.has_pt_dynamic && self.load_segments > 0
    }

    /// Returns `true` if this ELF has no `PT_INTERP` (allows static-PIE too,
    /// though `-static` binaries satisfy the stricter [`Self::is_fully_static`]).
    pub fn has_no_interp(&self) -> bool {
        !self.has_pt_interp && self.load_segments > 0
    }

    pub fn arch(&self) -> Option<Arch> {
        match self.machine {
            EM_X86_64 => Some(Arch::X86_64),
            EM_AARCH64 => Some(Arch::Aarch64),
            _ => None,
        }
    }
}

/// Inspect an ELF binary on disk.
pub fn inspect_elf_file(path: &Path) -> Result<ElfInfo, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("failed to read ELF {}: {e}", path.display()))?;
    inspect_elf_bytes(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Inspect raw ELF binary bytes without executing external tools.
pub fn inspect_elf_bytes(bytes: &[u8]) -> Result<ElfInfo, String> {
    if bytes.len() < 16 {
        return Err(format!(
            "file too short for ELF header ({} bytes)",
            bytes.len()
        ));
    }
    if bytes[0..4] != ELF_MAGIC {
        return Err("not an ELF file (invalid magic bytes)".into());
    }
    let class = bytes[4];
    let data = bytes[5];
    let is_64bit = match class {
        ELFCLASS64 => true,
        ELFCLASS32 => false,
        other => return Err(format!("unsupported ELF class {other}")),
    };
    let is_le = match data {
        ELFDATA2LSB => true,
        ELFDATA2MSB => false,
        other => return Err(format!("unsupported ELF endianness {other}")),
    };

    let read_u16 = |off: usize| -> Result<u16, String> {
        let end = off
            .checked_add(2)
            .ok_or_else(|| "ELF offset overflow".to_string())?;
        let slice: [u8; 2] = bytes
            .get(off..end)
            .ok_or_else(|| "truncated ELF header".to_string())?
            .try_into()
            .unwrap();
        Ok(if is_le {
            u16::from_le_bytes(slice)
        } else {
            u16::from_be_bytes(slice)
        })
    };
    let read_u32 = |off: usize| -> Result<u32, String> {
        let end = off
            .checked_add(4)
            .ok_or_else(|| "ELF offset overflow".to_string())?;
        let slice: [u8; 4] = bytes
            .get(off..end)
            .ok_or_else(|| "truncated ELF header".to_string())?
            .try_into()
            .unwrap();
        Ok(if is_le {
            u32::from_le_bytes(slice)
        } else {
            u32::from_be_bytes(slice)
        })
    };
    let read_u64 = |off: usize| -> Result<u64, String> {
        let end = off
            .checked_add(8)
            .ok_or_else(|| "ELF offset overflow".to_string())?;
        let slice: [u8; 8] = bytes
            .get(off..end)
            .ok_or_else(|| "truncated ELF header".to_string())?
            .try_into()
            .unwrap();
        Ok(if is_le {
            u64::from_le_bytes(slice)
        } else {
            u64::from_be_bytes(slice)
        })
    };

    let (elf_type, machine, phoff, phentsize, phnum) = if is_64bit {
        if bytes.len() < 64 {
            return Err("truncated ELF64 header".into());
        }
        let phoff = usize::try_from(read_u64(32)?).map_err(|_| "ELF64 phoff overflow")?;
        (
            read_u16(16)?,
            read_u16(18)?,
            phoff,
            read_u16(54)? as usize,
            read_u16(56)?,
        )
    } else {
        if bytes.len() < 52 {
            return Err("truncated ELF32 header".into());
        }
        let phoff = usize::try_from(read_u32(28)?).map_err(|_| "ELF32 phoff overflow")?;
        (
            read_u16(16)?,
            read_u16(18)?,
            phoff,
            read_u16(42)? as usize,
            read_u16(44)?,
        )
    };

    let min_phent = if is_64bit { 56 } else { 32 };
    if phnum > 0 && phentsize < min_phent {
        return Err(format!("invalid ELF program header entry size {phentsize}"));
    }

    let mut load_segments = 0usize;
    let mut has_pt_interp = false;
    let mut interp = None;
    let mut has_pt_dynamic = false;

    for i in 0..phnum as usize {
        let off = phoff
            .checked_add(i.checked_mul(phentsize).ok_or("phdr offset overflow")?)
            .ok_or("phdr offset overflow")?;
        let end = off.checked_add(phentsize).ok_or("phdr offset overflow")?;
        if end > bytes.len() {
            return Err(format!("truncated ELF program header table at entry {i}"));
        }
        let p_type = read_u32(off)?;
        match p_type {
            PT_LOAD => load_segments += 1,
            PT_DYNAMIC => has_pt_dynamic = true,
            PT_INTERP => {
                has_pt_interp = true;
                let (p_offset, p_filesz) = if is_64bit {
                    (read_u64(off + 8)? as usize, read_u64(off + 32)? as usize)
                } else {
                    (read_u32(off + 4)? as usize, read_u32(off + 16)? as usize)
                };
                if let Some(raw) = bytes.get(p_offset..p_offset.saturating_add(p_filesz)) {
                    let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
                    interp = Some(String::from_utf8_lossy(trimmed).into_owned());
                }
            }
            _ => {}
        }
    }

    Ok(ElfInfo {
        is_64bit,
        is_little_endian: is_le,
        elf_type,
        machine,
        phnum,
        load_segments,
        has_pt_interp,
        interp,
        has_pt_dynamic,
    })
}

/// Verify that `path` is a fully static ELF64 binary for `expected_arch` with
/// zero `PT_INTERP` header.
pub fn verify_static_elf(path: &Path, expected_arch: Option<Arch>) -> Result<ElfInfo, String> {
    let info = inspect_elf_file(path)?;
    if !info.is_64bit {
        return Err(format!("{}: expected 64-bit ELF", path.display()));
    }
    if info.has_pt_interp {
        return Err(format!(
            "{}: binary is dynamically linked (PT_INTERP={:?}); expected fully static ELF",
            path.display(),
            info.interp
        ));
    }
    if info.has_pt_dynamic {
        return Err(format!(
            "{}: binary contains PT_DYNAMIC; expected fully static ELF (`-static`)",
            path.display()
        ));
    }
    if info.load_segments == 0 {
        return Err(format!("{}: ELF has zero PT_LOAD segments", path.display()));
    }
    if let Some(arch) = expected_arch
        && info.machine != arch.elf_machine()
    {
        return Err(format!(
            "{}: ELF machine {} does not match expected architecture {} ({})",
            path.display(),
            info.machine,
            arch,
            arch.elf_machine()
        ));
    }
    Ok(info)
}
