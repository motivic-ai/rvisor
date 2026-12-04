//! Host CPU feature probing on Linux (`aarch64` and `x86_64`) and portable feature decoders.

mod arm64;
#[cfg(test)]
mod tests;
mod x86_64;

pub use arm64::{
    Arm64HostInfo, arm64_ami_cpu_caps_mask, decode_ctr_dminline_bytes, decode_ctr_iminline_bytes,
    decode_dczid_block_bytes,
};
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use arm64::{arm64_host_info, guest_pac_keys_disabled, host_cpu_features};

pub use x86_64::{
    X86_64HostInfo, decode_clflush_line_bytes, x86_64_ami_cpu_caps_mask, x86_64_microarch_level,
};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use x86_64::{host_cpu_features, x86_64_host_info};

/// Bit positions of `rvisor_infra_ami::cpu_caps::X86_*` (bits `0..=7`) and `ARM64_*`
/// (bits `32..=38`). Mirrored here because this crate sits below `rvisor-infra-ami` and must not
/// depend on it; `rvisor-infra-ami` owns the canonical values.
mod ami_caps {
    pub const X86_SSE4_2: u64 = 1 << 0;
    pub const X86_AES_NI: u64 = 1 << 1;
    pub const X86_PCLMULQDQ: u64 = 1 << 2;
    pub const X86_AVX2: u64 = 1 << 3;
    pub const X86_AVX512F: u64 = 1 << 4;
    pub const X86_AVX512_VNNI: u64 = 1 << 5;
    pub const X86_AVX512_BF16: u64 = 1 << 6;
    pub const X86_AMX_TILE: u64 = 1 << 7;

    pub const ARM64_NEON: u64 = 1 << 32;
    pub const ARM64_CRYPTO_AES: u64 = 1 << 33;
    pub const ARM64_LSE: u64 = 1 << 34;
    pub const ARM64_DOTPROD: u64 = 1 << 35;
    pub const ARM64_BF16: u64 = 1 << 36;
    pub const ARM64_SVE: u64 = 1 << 37;
    pub const ARM64_SVE2: u64 = 1 << 38;
}
