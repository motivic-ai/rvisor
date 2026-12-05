//! NVIDIA MIG capability lookup (`max_mig_units`) and MIG profile geometry parsing.

/// NVIDIA PCI vendor ID (`0x10de`).
pub const NVIDIA_PCI_VENDOR_ID: u16 = 0x10de;

/// Parsed NVIDIA MIG slice profile specification (e.g. `1g.10gb`, `2g.20gb`, `3g.40gb+me`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigProfileSpec {
    /// Base MIG compute slice units (`k` in `kg.<mem>gb`, e.g. `1`, `2`, `3`, `4`, `7`).
    pub units: u16,
    /// Memory footprint in GiB parsed from `<mem>gb` (e.g. `10`, `20`, `40`, `80`, `141`).
    pub memory_gib: u32,
    /// Whether the profile includes the media-engine suffix (`+me`).
    pub media_engine: bool,
    /// Canonical lower-case profile string (e.g. `"1g.10gb"` or `"1g.10gb+me"`).
    pub raw: String,
}

/// Parses an NVIDIA MIG profile name such as `"1g.10gb"`, `"2g.20gb"`, `"3g.40gb+me"`,
/// or `"7g.141gb"` into a structured [`MigProfileSpec`].
///
/// Returns `None` for empty strings, malformed strings, zero units, or zero memory.
#[must_use]
pub fn parse_mig_profile(profile: &str) -> Option<MigProfileSpec> {
    let trimmed = profile.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (core, media_engine) = match lower.strip_suffix("+me") {
        Some(base) => (base, true),
        None => (lower.as_str(), false),
    };
    let (compute_part, mem_part) = core.split_once('.')?;
    let units_str = compute_part.strip_suffix('g')?;
    let mem_str = mem_part.strip_suffix("gb")?;

    if !is_strict_positive_digits(units_str) || !is_strict_positive_digits(mem_str) {
        return None;
    }
    let units: u16 = units_str.parse().ok()?;
    let memory_gib: u32 = mem_str.parse().ok()?;
    if units == 0 || memory_gib == 0 {
        return None;
    }
    Some(MigProfileSpec {
        units,
        memory_gib,
        media_engine,
        raw: lower,
    })
}

fn is_strict_positive_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && !(s.len() > 1 && s.starts_with('0'))
}

/// Infers the maximum base MIG slice units (`max_mig_units`) for a physical NVIDIA GPU
/// from its PCI vendor/device IDs and/or model name.
///
/// Known MIG GPU families:
/// - **7 base units**: A100, A800, H100, H200, H800, B100, B200, B300, GB200, GB300.
/// - **4 base units**: A30, RTX PRO 6000 Blackwell (Server/Workstation).
/// - **`None`**: non-NVIDIA cards or NVIDIA cards without MIG support (GeForce RTX, L4, L40/L40S, A10/A10G, A40, T4, V100).
#[must_use]
pub fn infer_max_mig_units(
    pci_vendor_id: Option<u16>,
    pci_device_id: Option<u16>,
    model: &str,
) -> Option<u16> {
    if let Some(vendor) = pci_vendor_id
        && vendor != NVIDIA_PCI_VENDOR_ID
    {
        return None;
    }

    if let Some(device_id) = pci_device_id
        && let Some(units) = max_mig_units_for_pci_device_id(device_id)
    {
        return Some(units);
    }

    max_mig_units_for_model(model)
}

fn max_mig_units_for_pci_device_id(device_id: u16) -> Option<u16> {
    match device_id {
        // Ampere A100 / A800 (7 base MIG units)
        0x20B0 // A100 SXM4 40GB
        | 0x20B2 // A100 SXM4 80GB
        | 0x20B5 // A100 PCIe 80GB
        | 0x20F1 // A100 PCIe 40GB
        | 0x20F3 // A800 PCIe 80GB
        | 0x20F5 // A800 SXM4 80GB
        // Hopper H100 / H200 / H800 (7 base MIG units)
        | 0x2321 // H100 NVL 94GB
        | 0x2324 // H800 PCIe
        | 0x2329 // H800 SXM5
        | 0x2330 // H100 SXM5 80GB
        | 0x2331 // H100 PCIe 80GB
        | 0x2335 // H200 SXM 141GB
        | 0x2336 // H100 SXM5 64GB
        | 0x233B // H200 NVL 141GB
        // Blackwell B100 / B200 / GB200 (7 base MIG units)
        | 0x2900 // B100
        | 0x2901 // B200
        | 0x2941 // GB200
        => Some(7),
        // Ampere A30 (4 base MIG units)
        0x20B7 => Some(4),
        _ => None,
    }
}

fn max_mig_units_for_model(model: &str) -> Option<u16> {
    let upper = model.to_ascii_uppercase();
    if upper.contains("RTX PRO 6000") {
        return Some(4);
    }
    let tokens: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for token in tokens {
        match token {
            "A30" => return Some(4),
            "A100" | "A800" | "H100" | "H200" | "H800" | "B100" | "B200" | "B300" | "GB200"
            | "GB300" => return Some(7),
            _ => {}
        }
    }
    None
}
