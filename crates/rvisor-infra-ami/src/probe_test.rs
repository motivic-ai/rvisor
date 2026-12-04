use super::*;

#[test]
fn cpu_list_count_valid_and_invalid() {
    assert_eq!(parse_cpu_list_count("0\n").unwrap(), 1);
    assert_eq!(parse_cpu_list_count("0-7").unwrap(), 8);
    assert_eq!(parse_cpu_list_count("0-15,32-47\n").unwrap(), 32);
    assert_eq!(parse_cpu_list_count("0,2,4-7").unwrap(), 6);

    assert!(parse_cpu_list_count("").is_err());
    assert!(parse_cpu_list_count("   \n").is_err());
    assert!(parse_cpu_list_count("5-2").is_err());
    assert!(parse_cpu_list_count("0,,2").is_err());
    assert!(parse_cpu_list_count("0-1-2").is_err());
    assert!(parse_cpu_list_count("abc").is_err());
    assert!(parse_cpu_list_count("0-4294967295").is_err());
}

#[test]
fn meminfo_total_mib_valid_and_invalid() {
    let meminfo = "MemTotal:       67108864 kB\nMemFree:        65000000 kB\n";
    assert_eq!(parse_meminfo_total_mib(meminfo).unwrap(), 65_536);

    assert!(parse_meminfo_total_mib("MemFree: 1024 kB\n").is_err());
    assert!(parse_meminfo_total_mib("MemTotal: 0 kB\n").is_err());
    assert!(parse_meminfo_total_mib("MemTotal: abc kB\n").is_err());
    assert!(parse_meminfo_total_mib("MemTotal: 1024 MB\n").is_err());
}

#[test]
fn cpuinfo_caps_mask_intersects_stanzas() {
    let x86 = "\
processor\t: 0
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16 amx_tile

processor\t: 1
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16
";
    assert_eq!(
        parse_cpuinfo_caps_mask(ARCH_X86_64, x86),
        cpu_caps::X86_AVX512_AI
    );

    let arm64 = "\
processor\t: 0
Features\t: fp asimd aes atomics asimddp bf16 sve sve2

processor\t: 1
Features\t: fp asimd aes atomics asimddp bf16 sve
";
    assert_eq!(
        parse_cpuinfo_caps_mask(ARCH_AARCH64, arm64),
        cpu_caps::ARM64_GRAVITON3_SET
    );

    assert_eq!(parse_cpuinfo_caps_mask("riscv64", x86), 0);
    assert_eq!(parse_cpuinfo_caps_mask(ARCH_X86_64, ""), 0);
}

#[test]
fn nvidia_pci_device_mapping() {
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x1eb8), Some("nvidia-t4"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2237), Some("nvidia-a10g"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x27b8), Some("nvidia-l4"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x26b9), Some("nvidia-l40s"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b0), Some("nvidia-a100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b2), Some("nvidia-a100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x20b5), Some("nvidia-a100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x20f1), Some("nvidia-a100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2330), Some("nvidia-h100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2331), Some("nvidia-h100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2324), Some("nvidia-h100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2335), Some("nvidia-h100"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x233b), Some("nvidia-h200"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x2901), Some("nvidia-b200"));
    assert_eq!(nvidia_gpu_kind_from_pci_device(0x9999), None);
}
