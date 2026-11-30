//! Monotonic `vN` binary versioning and `N`/`N-1` rollout skew verification.

use std::fmt;
use std::str::FromStr;

/// Exact monotonic integer binary version (`vN`, for example `v1`, `v42`) shared across worker,
/// warden, and control-plane binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BinaryVersion(pub u64);

impl BinaryVersion {
    /// Construct a [`BinaryVersion`] from a raw positive integer (`>= 1`).
    ///
    /// Returns `None` if `version == 0`.
    pub const fn new(version: u64) -> Option<Self> {
        if version == 0 {
            None
        } else {
            Some(Self(version))
        }
    }

    /// Underlying numeric version counter.
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Returns `true` if this version is a valid positive monotonic version (`>= 1`).
    pub const fn is_valid(self) -> bool {
        self.0 >= 1
    }

    /// Parse a `"vN"` version tag (for example `"v1"` or `"v42"`).
    ///
    /// Rejects `"v0"`, leading zeros (`"v01"`), missing `"v"` prefix, whitespace, signs,
    /// non-ASCII digits, and `u64` overflow.
    pub fn parse_tag(s: &str) -> Result<Self, BinaryVersionParseError> {
        let Some(digits) = s.strip_prefix('v') else {
            return Err(BinaryVersionParseError::MissingPrefix);
        };
        if digits.is_empty() {
            return Err(BinaryVersionParseError::EmptyNumber);
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BinaryVersionParseError::InvalidDigits);
        }
        if digits.starts_with('0') {
            return if digits == "0" {
                Err(BinaryVersionParseError::ZeroVersion)
            } else {
                Err(BinaryVersionParseError::LeadingZero)
            };
        }
        let n = digits
            .parse::<u64>()
            .map_err(|_| BinaryVersionParseError::Overflow)?;
        Ok(Self(n))
    }

    /// Return the next monotonic version (`self.0 + 1`), or `None` on overflow.
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Return the immediately preceding version (`self.0 - 1`), or `None` for `v0`/`v1`.
    pub const fn previous(self) -> Option<Self> {
        if self.0 <= 1 {
            None
        } else {
            Some(Self(self.0 - 1))
        }
    }
}

impl fmt::Display for BinaryVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

impl FromStr for BinaryVersion {
    type Err = BinaryVersionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_tag(s)
    }
}

/// Error returned when parsing a [`BinaryVersion`] tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryVersionParseError {
    /// Input did not begin with the required lowercase `'v'` prefix.
    MissingPrefix,
    /// Input was `"v"` with no numeric digits following it.
    EmptyNumber,
    /// Numeric portion contained non-ASCII-digit characters.
    InvalidDigits,
    /// Version `v0` is reserved/invalid; monotonic versions start at `v1`.
    ZeroVersion,
    /// Leading zeros such as `"v01"` are rejected so canonical formatting is unique.
    LeadingZero,
    /// Numeric value overflowed `u64`.
    Overflow,
}

impl fmt::Display for BinaryVersionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrefix => f.write_str("binary version must start with 'v'"),
            Self::EmptyNumber => f.write_str("binary version is missing numeric digits after 'v'"),
            Self::InvalidDigits => f.write_str("binary version contains non-digit characters"),
            Self::ZeroVersion => f.write_str("binary version v0 is invalid; versions start at v1"),
            Self::LeadingZero => f.write_str("binary version must not have leading zeros"),
            Self::Overflow => f.write_str("binary version overflows u64"),
        }
    }
}

impl std::error::Error for BinaryVersionParseError {}

/// Allowed rollout compatibility window (`[min_supported, current]`) for worker, warden, and
/// control-plane upgrades.
///
/// The standard production policy is `N`/`N-1` skew: when the fleet target is `vN`, both `vN` and
/// `v(N-1)` (or only `v1` when `N == 1`) are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRolloutWindow {
    min_supported: BinaryVersion,
    current: BinaryVersion,
}

impl VersionRolloutWindow {
    /// Construct the standard `N`/`N-1` rollout window for target `current`.
    ///
    /// For `v1`, the window is `[v1, v1]`. For `vN` (`N >= 2`), the window is `[v(N-1), vN]`.
    /// Returns an error if `current` is `v0`.
    pub const fn n_minus_one(current: BinaryVersion) -> Result<Self, VersionSkewError> {
        if !current.is_valid() {
            return Err(VersionSkewError::InvalidVersion(current));
        }
        let min_supported = match current.previous() {
            Some(prev) => prev,
            None => current,
        };
        Ok(Self {
            min_supported,
            current,
        })
    }

    /// Construct an explicit inclusive rollout window `[min_supported, current]`.
    ///
    /// Rejects `v0` or inverted bounds (`min_supported > current`).
    pub const fn new(
        min_supported: BinaryVersion,
        current: BinaryVersion,
    ) -> Result<Self, VersionSkewError> {
        if !min_supported.is_valid() {
            return Err(VersionSkewError::InvalidVersion(min_supported));
        }
        if !current.is_valid() {
            return Err(VersionSkewError::InvalidVersion(current));
        }
        if min_supported.0 > current.0 {
            return Err(VersionSkewError::InvalidWindow {
                min_supported,
                current,
            });
        }
        Ok(Self {
            min_supported,
            current,
        })
    }

    /// Minimum supported version in this rollout window.
    pub const fn min_supported(self) -> BinaryVersion {
        self.min_supported
    }

    /// Current / target version in this rollout window.
    pub const fn current(self) -> BinaryVersion {
        self.current
    }

    /// Returns `true` if `version` is valid and within `[min_supported, current]`.
    pub const fn is_supported(self, version: BinaryVersion) -> bool {
        version.is_valid() && version.0 >= self.min_supported.0 && version.0 <= self.current.0
    }

    /// Verify that `observed` lies within this rollout window.
    pub const fn check(self, observed: BinaryVersion) -> Result<(), VersionSkewError> {
        if !observed.is_valid() {
            return Err(VersionSkewError::InvalidVersion(observed));
        }
        if observed.0 < self.min_supported.0 {
            return Err(VersionSkewError::TooOld {
                observed,
                min_supported: self.min_supported,
                current: self.current,
            });
        }
        if observed.0 > self.current.0 {
            return Err(VersionSkewError::TooNew {
                observed,
                min_supported: self.min_supported,
                current: self.current,
            });
        }
        Ok(())
    }

    /// Returns `true` if two valid versions are within `N`/`N-1` skew (`|a - b| <= 1`).
    pub const fn is_skew_compatible(a: BinaryVersion, b: BinaryVersion) -> bool {
        a.is_valid() && b.is_valid() && a.0.abs_diff(b.0) <= 1
    }
}

/// Error returned when a [`BinaryVersion`] fails a rollout window or skew check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSkewError {
    /// Version `v0` is never valid.
    InvalidVersion(BinaryVersion),
    /// Window bounds were inverted (`min_supported > current`).
    InvalidWindow {
        min_supported: BinaryVersion,
        current: BinaryVersion,
    },
    /// Observed version is older than the rollout floor.
    TooOld {
        observed: BinaryVersion,
        min_supported: BinaryVersion,
        current: BinaryVersion,
    },
    /// Observed version is newer than the rollout ceiling.
    TooNew {
        observed: BinaryVersion,
        min_supported: BinaryVersion,
        current: BinaryVersion,
    },
}

impl fmt::Display for VersionSkewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVersion(v) => write!(f, "invalid binary version {v}"),
            Self::InvalidWindow {
                min_supported,
                current,
            } => write!(
                f,
                "invalid rollout window: min_supported {min_supported} > current {current}"
            ),
            Self::TooOld {
                observed,
                min_supported,
                current,
            } => write!(
                f,
                "binary version {observed} is below supported rollout window [{min_supported}, {current}]"
            ),
            Self::TooNew {
                observed,
                min_supported,
                current,
            } => write!(
                f,
                "binary version {observed} exceeds supported rollout window [{min_supported}, {current}]"
            ),
        }
    }
}

impl std::error::Error for VersionSkewError {}
