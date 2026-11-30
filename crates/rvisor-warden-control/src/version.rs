//! Monotonic integer binary versioning (`vN`) and snapshot minimum-build checks
//! for `rvisor-warden`.

use crate::error::ControlError;

/// Monotonic integer binary version for `rvisor-warden` (`v1`, `v2`, ...).
pub const WARDEN_BINARY_VERSION: u64 = rvisor_protocol::BINARY_VERSION;

/// Canonical `vN` tag corresponding to [`WARDEN_BINARY_VERSION`].
pub const WARDEN_BINARY_VERSION_TAG: &str = rvisor_protocol::BINARY_VERSION_TAG;

/// Parse a canonical monotonic binary version tag (`"v1"`, `"v2"`, ...) into its
/// positive integer version number.
///
/// Rejects empty strings, missing lowercase `'v'` prefix, zero (`"v0"`), leading
/// zeros (`"v01"`), signs, whitespace, non-ASCII digits, and `u64` overflow.
pub fn parse_binary_version_tag(tag: &str) -> Option<u64> {
    let suffix = tag.strip_prefix('v')?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if suffix.len() > 1 && suffix.starts_with('0') {
        return None;
    }
    let version = suffix.parse::<u64>().ok()?;
    (version > 0).then_some(version)
}

/// Enforce that `current_build >= minimum_build`.
///
/// Returns [`ControlError::IncompatibleBuild`] when a snapshot or operation requires
/// a newer warden binary build than the running warden.
pub fn check_minimum_warden_build(
    minimum_build: u64,
    current_build: u64,
) -> Result<(), ControlError> {
    if current_build < minimum_build {
        return Err(ControlError::IncompatibleBuild {
            minimum_build,
            current_build,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_version_constants_are_consistent() {
        assert_eq!(WARDEN_BINARY_VERSION, 1);
        assert_eq!(WARDEN_BINARY_VERSION_TAG, "v1");
        assert_eq!(
            parse_binary_version_tag(WARDEN_BINARY_VERSION_TAG),
            Some(WARDEN_BINARY_VERSION)
        );
    }

    #[test]
    fn parse_binary_version_tag_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_binary_version_tag("v1"), Some(1));
        assert_eq!(parse_binary_version_tag("v2"), Some(2));
        assert_eq!(parse_binary_version_tag("v42"), Some(42));
        assert_eq!(
            parse_binary_version_tag("v18446744073709551615"),
            Some(u64::MAX)
        );

        assert_eq!(parse_binary_version_tag(""), None);
        assert_eq!(parse_binary_version_tag("v"), None);
        assert_eq!(parse_binary_version_tag("1"), None);
        assert_eq!(parse_binary_version_tag("V1"), None);
        assert_eq!(parse_binary_version_tag("v0"), None);
        assert_eq!(parse_binary_version_tag("v01"), None);
        assert_eq!(parse_binary_version_tag("v+1"), None);
        assert_eq!(parse_binary_version_tag("v-1"), None);
        assert_eq!(parse_binary_version_tag(" v1"), None);
        assert_eq!(parse_binary_version_tag("v1 "), None);
        assert_eq!(parse_binary_version_tag("v1.0"), None);
        assert_eq!(parse_binary_version_tag("v18446744073709551616"), None);
    }

    #[test]
    fn check_minimum_warden_build_enforces_floor() {
        assert!(check_minimum_warden_build(0, 1).is_ok());
        assert!(check_minimum_warden_build(1, 1).is_ok());
        assert!(check_minimum_warden_build(1, 5).is_ok());

        let err = check_minimum_warden_build(3, 1).unwrap_err();
        assert!(matches!(
            err,
            ControlError::IncompatibleBuild {
                minimum_build: 3,
                current_build: 1
            }
        ));
        assert!(err.to_string().contains("v3"));
        assert!(err.to_string().contains("v1"));
    }
}
