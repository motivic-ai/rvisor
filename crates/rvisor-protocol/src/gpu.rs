use crate::WireError;

/// A zero-padded, lowercase GPU model selector from a job create record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuKind(pub(crate) [u8; 16]);

impl GpuKind {
    pub const ANY: Self = Self([0; 16]);

    pub fn new(kind: &str) -> Result<Self, WireError> {
        if kind.is_empty() || kind.len() > 16 || !kind.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(WireError::InvalidField(
                "gpu.kind must contain 1 to 16 ASCII graphic bytes",
            ));
        }
        let mut bytes = [0; 16];
        bytes[..kind.len()].copy_from_slice(kind.as_bytes());
        bytes.make_ascii_lowercase();
        Ok(Self(bytes))
    }

    pub fn as_str(&self) -> &str {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(16);
        std::str::from_utf8(&self.0[..end]).expect("validated ASCII GPU kind")
    }

    pub fn matches(&self, model: &str) -> bool {
        *self == Self::ANY || gpu_model_matches(model, self.as_str())
    }

    pub(crate) fn validate(self, count: u16) -> Result<(), WireError> {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(16);
        if (end > 0 && count == 0)
            || self.0[end..].iter().any(|&b| b != 0)
            || !self.0[..end]
                .iter()
                .all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase())
        {
            return Err(WireError::InvalidField("gpu.kind"));
        }
        Ok(())
    }
}

/// Token-based case-insensitive GPU model matcher.
///
/// Splits both `advertised_model` and `requested_kind` on non-alphanumeric separators
/// (`' '`, `'-'`, `'_'`, `'/'`, etc.) and checks that every requested token appears as an
/// exact token in `advertised_model`. This matches `"H100"` or `"H100-80GB"` against
/// `"NVIDIA H100 80GB HBM3"` while preventing false positives such as `"A10"` matching
/// `"NVIDIA A100-SXM4-80GB"` or `"L4"` matching `"NVIDIA L40S"`.
pub fn gpu_model_matches(advertised_model: &str, requested_kind: &str) -> bool {
    let req_tokens: Vec<String> = split_model_tokens(requested_kind);
    if req_tokens.is_empty() {
        return false;
    }
    let adv_tokens: Vec<String> = split_model_tokens(advertised_model);
    if adv_tokens.is_empty() {
        return false;
    }
    req_tokens
        .iter()
        .all(|rt| adv_tokens.iter().any(|at| at == rt))
}

fn split_model_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gpu_model_token_matching_avoids_false_positives() {
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "H100"));
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "h100-80gb"));
        assert!(gpu_model_matches("NVIDIA H100 80GB HBM3", "nvidia-h100"));
        assert!(gpu_model_matches("NVIDIA L4", "L4"));
        assert!(!gpu_model_matches("NVIDIA L40S", "L4"));
        assert!(!gpu_model_matches("NVIDIA A100-SXM4-80GB", "A10"));
        assert!(gpu_model_matches("NVIDIA A100-SXM4-80GB", "A100"));
        assert!(!gpu_model_matches("NVIDIA H100 80GB HBM3", ""));
    }

    #[test]
    fn kind_constructor() {
        assert_eq!(GpuKind::new("H100-80GB").unwrap().as_str(), "h100-80gb");
        assert!(GpuKind::new("").is_err());
        assert!(GpuKind::new("12345678901234567").is_err());
        assert!(GpuKind::new("1234567890123456").is_ok());
    }
}
