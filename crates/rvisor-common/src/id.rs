//! Canonical opaque resource identifiers and `Idempotency-Key` validation.
//!
//! Every user-visible resource ID follows the `#2906` hyphenated grammar:
//! `<prefix><20-char lowercase Crockford base32>`, where the 20-character body
//! encodes 100 bits in big-endian 5-bit groups using the alphabet
//! `0123456789abcdefghjkmnpqrstvwxyz` (matching `rvisor-protocol::ids`).

use std::fmt;

/// Fixed byte length of the lowercase Crockford base32 body of an opaque ID.
pub const OPAQUE_ID_BODY_LEN: usize = 20;

/// Number of bits encoded in an opaque ID body (`20 * 5 = 100`).
pub const OPAQUE_ID_BITS: u32 = 100;

/// Bitmask covering the 100-bit payload of an opaque ID (`(1 << 100) - 1`).
pub const OPAQUE_ID_MASK: u128 = (1u128 << OPAQUE_ID_BITS) - 1;

/// Canonical prefix for job / sandbox IDs.
pub const ID_PREFIX_JOB: &str = "job-";
/// Canonical prefix for snapshot IDs.
pub const ID_PREFIX_SNAP: &str = "snap-";
/// Canonical prefix for image IDs.
pub const ID_PREFIX_IMAGE: &str = "image-";
/// Canonical prefix for image build IDs.
pub const ID_PREFIX_BUILD: &str = "build-";
/// Canonical prefix for image build context IDs.
pub const ID_PREFIX_BUILD_CTX: &str = "build-ctx-";
/// Canonical prefix for app IDs.
pub const ID_PREFIX_APP: &str = "app-";
/// Canonical prefix for function IDs.
pub const ID_PREFIX_FUNC: &str = "func-";
/// Canonical prefix for function call IDs.
pub const ID_PREFIX_CALL: &str = "call-";
/// Canonical prefix for workflow IDs.
pub const ID_PREFIX_WF: &str = "wf-";
/// Canonical prefix for workflow run IDs.
pub const ID_PREFIX_WF_RUN: &str = "wf-run-";
/// Canonical prefix for cron schedule IDs.
pub const ID_PREFIX_CRON: &str = "cron-";
/// Canonical prefix for group IDs.
pub const ID_PREFIX_GROUP: &str = "group-";
/// Canonical prefix for volume IDs.
pub const ID_PREFIX_VOL: &str = "vol-";
/// Canonical prefix for secret IDs.
pub const ID_PREFIX_SECRET: &str = "secret-";
/// Canonical prefix for tunnel IDs.
pub const ID_PREFIX_TUNNEL: &str = "tunnel-";
/// Canonical prefix for certificate IDs.
pub const ID_PREFIX_CERT: &str = "cert-";
/// Canonical prefix for API key resource IDs.
pub const ID_PREFIX_KEY: &str = "key-";
/// Canonical prefix for service token resource IDs.
pub const ID_PREFIX_TOK: &str = "tok-";
/// Canonical prefix for workspace IDs.
pub const ID_PREFIX_WS: &str = "ws-";
/// Canonical prefix for worker IDs.
pub const ID_PREFIX_WORKER: &str = "worker-";
/// Canonical prefix for router token resource IDs.
pub const ID_PREFIX_ROUTER_TOK: &str = "router-tok-";

/// All 21 canonical resource ID prefixes.
///
/// Longer overlapping prefixes (`build-ctx-`, `wf-run-`) appear before their
/// shorter counterparts (`build-`, `wf-`) so prefix scans match the most
/// specific kind first.
pub const ALL_ID_PREFIXES: &[&str] = &[
    ID_PREFIX_JOB,
    ID_PREFIX_SNAP,
    ID_PREFIX_IMAGE,
    ID_PREFIX_BUILD_CTX,
    ID_PREFIX_BUILD,
    ID_PREFIX_APP,
    ID_PREFIX_FUNC,
    ID_PREFIX_CALL,
    ID_PREFIX_WF_RUN,
    ID_PREFIX_WF,
    ID_PREFIX_CRON,
    ID_PREFIX_GROUP,
    ID_PREFIX_VOL,
    ID_PREFIX_SECRET,
    ID_PREFIX_TUNNEL,
    ID_PREFIX_CERT,
    ID_PREFIX_KEY,
    ID_PREFIX_TOK,
    ID_PREFIX_WS,
    ID_PREFIX_WORKER,
    ID_PREFIX_ROUTER_TOK,
];

/// Secret credential prefix for API keys.
pub const CRED_PREFIX_API_KEY: &str = "rvk_";
/// Secret credential prefix for service tokens.
pub const CRED_PREFIX_SERVICE_TOKEN: &str = "rvst_";
/// Secret credential prefix for router tokens.
pub const CRED_PREFIX_ROUTER_TOKEN: &str = "rvrt_";

/// Maximum allowed byte length for an `Idempotency-Key` header value.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const CROCKFORD_INVALID: u8 = 0xFF;

const CROCKFORD_DECODE: [u8; 256] = {
    let mut table = [CROCKFORD_INVALID; 256];
    let mut i = 0usize;
    while i < 32 {
        table[CROCKFORD_ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    table
};

const UNKNOWN_PREFIX: &str = "<unknown>";

/// Errors returned when decoding or validating an opaque resource ID.
///
/// `Display` messages never echo arbitrary untrusted input bytes, making them
/// safe to surface directly in API responses and logs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IdError {
    /// Input did not begin with the required prefix (nor any other known prefix).
    MissingPrefix { expected: &'static str },
    /// Input began with a different known resource ID prefix than expected.
    WrongKind {
        expected: &'static str,
        found: &'static str,
    },
    /// Input byte length did not match the expected fixed length.
    Length { expected: usize, found: usize },
    /// Input contained a byte outside the lowercase Crockford base32 alphabet
    /// at zero-based byte offset `index`.
    Character { index: usize },
    /// Decoded 100-bit value exceeded `u64::MAX`.
    Overflow,
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrefix { expected } => {
                write!(f, "missing id prefix \"{expected}\"")
            }
            Self::WrongKind { expected, found } => {
                write!(f, "expected id with prefix \"{expected}\", got \"{found}\"")
            }
            Self::Length { expected, found } => {
                write!(
                    f,
                    "invalid id length: expected {expected} bytes, got {found}"
                )
            }
            Self::Character { index } => {
                write!(f, "invalid id character at byte {index}")
            }
            Self::Overflow => f.write_str("id value overflows 64 bits"),
        }
    }
}

impl std::error::Error for IdError {}

/// Errors returned when validating an `Idempotency-Key` value.
///
/// `Display` messages never echo arbitrary untrusted input bytes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IdempotencyKeyError {
    /// Key was empty.
    Empty,
    /// Key exceeded [`MAX_IDEMPOTENCY_KEY_LEN`] bytes.
    TooLong { len: usize, max: usize },
    /// Key contained a byte outside visible ASCII (`0x21..=0x7e`) at zero-based
    /// byte offset `index`.
    InvalidByte { index: usize },
}

impl fmt::Display for IdempotencyKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("idempotency key must not be empty"),
            Self::TooLong { len, max } => {
                write!(f, "idempotency key too long: {len} bytes (max {max})")
            }
            Self::InvalidByte { index } => {
                write!(f, "invalid idempotency key byte at offset {index}")
            }
        }
    }
}

impl std::error::Error for IdempotencyKeyError {}

/// Encode the low 100 bits of `bits` as 20 lowercase Crockford base32 ASCII
/// bytes in big-endian 5-bit group order.
pub const fn encode_crockford_20(bits: u128) -> [u8; OPAQUE_ID_BODY_LEN] {
    let mut out = [0u8; OPAQUE_ID_BODY_LEN];
    let mut j = 0usize;
    while j < OPAQUE_ID_BODY_LEN {
        let shift = 95 - 5 * j;
        out[j] = CROCKFORD_ALPHABET[((bits >> shift) & 0x1F) as usize];
        j += 1;
    }
    out
}

/// Decode a strict 20-character lowercase Crockford base32 string into a
/// 100-bit `u128`.
///
/// Rejects wrong length, uppercase letters, excluded Crockford letters
/// (`i`, `l`, `o`, `u`), whitespace, and non-ASCII bytes.
pub const fn decode_crockford_20(body: &str) -> Result<u128, IdError> {
    let bytes = body.as_bytes();
    if bytes.len() != OPAQUE_ID_BODY_LEN {
        return Err(IdError::Length {
            expected: OPAQUE_ID_BODY_LEN,
            found: bytes.len(),
        });
    }
    let mut bits = 0u128;
    let mut j = 0usize;
    while j < OPAQUE_ID_BODY_LEN {
        let digit = CROCKFORD_DECODE[bytes[j] as usize];
        if digit == CROCKFORD_INVALID {
            return Err(IdError::Character { index: j });
        }
        bits = (bits << 5) | (digit as u128);
        j += 1;
    }
    Ok(bits)
}

/// Format an opaque ID by prepending `prefix` to the 20-char Crockford base32
/// encoding of the low 100 bits of `bits`.
pub fn format_opaque_id(prefix: &str, bits: u128) -> String {
    let body = encode_crockford_20(bits);
    let body_str = match std::str::from_utf8(&body) {
        Ok(s) => s,
        Err(_) => unreachable!(),
    };
    let mut out = String::with_capacity(prefix.len() + OPAQUE_ID_BODY_LEN);
    out.push_str(prefix);
    out.push_str(body_str);
    out
}

/// Format an opaque ID from a 64-bit integer value.
pub fn format_opaque_id_u64(prefix: &str, value: u64) -> String {
    format_opaque_id(prefix, u128::from(value))
}

/// Format an opaque ID from 16 random/arbitrary bytes, interpreting them as
/// `u128::from_be_bytes(*bytes) & OPAQUE_ID_MASK`.
pub fn format_opaque_id_from_bytes(prefix: &str, bytes: &[u8; 16]) -> String {
    format_opaque_id(prefix, u128::from_be_bytes(*bytes) & OPAQUE_ID_MASK)
}

/// Parse an opaque ID with the exact `expected_prefix` and 20-char lowercase
/// Crockford base32 body into its 100-bit `u128` value.
///
/// If `raw` begins with a different known prefix from [`ALL_ID_PREFIXES`]
/// (including longer overlapping prefixes such as `"wf-run-"` when `"wf-"` was
/// expected, or `"build-ctx-"` when `"build-"` was expected), returns
/// [`IdError::WrongKind`].
///
/// Reported [`IdError::Length`] counts and [`IdError::Character`] byte offsets
/// are relative to the full `raw` input string.
pub fn parse_opaque_id(expected_prefix: &str, raw: &str) -> Result<u128, IdError> {
    let found_known = longest_known_prefix(raw);
    if let Some(body) = raw.strip_prefix(expected_prefix) {
        if let Some(found) = found_known
            && found.len() > expected_prefix.len()
        {
            return Err(IdError::WrongKind {
                expected: static_prefix(expected_prefix),
                found,
            });
        }
        return decode_crockford_20(body).map_err(|err| match err {
            IdError::Length { expected, found } => IdError::Length {
                expected: expected_prefix.len() + expected,
                found: expected_prefix.len() + found,
            },
            IdError::Character { index } => IdError::Character {
                index: expected_prefix.len() + index,
            },
            other => other,
        });
    }

    if let Some(found) = found_known {
        return Err(IdError::WrongKind {
            expected: static_prefix(expected_prefix),
            found,
        });
    }

    Err(IdError::MissingPrefix {
        expected: static_prefix(expected_prefix),
    })
}

/// Parse an opaque ID and narrow its decoded payload to `u64`.
///
/// Returns [`IdError::Overflow`] if the decoded 100-bit value exceeds `u64::MAX`.
pub fn parse_opaque_id_u64(expected_prefix: &str, raw: &str) -> Result<u64, IdError> {
    let bits = parse_opaque_id(expected_prefix, raw)?;
    u64::try_from(bits).map_err(|_| IdError::Overflow)
}

/// Validate that `raw` is a syntactically valid opaque ID with `expected_prefix`.
pub fn validate_opaque_id(expected_prefix: &str, raw: &str) -> Result<(), IdError> {
    parse_opaque_id(expected_prefix, raw).map(|_| ())
}

/// Validate an `Idempotency-Key` header value.
///
/// Accepts `1..=128` visible ASCII bytes (`0x21..=0x7e`). Rejects empty strings,
/// values longer than [`MAX_IDEMPOTENCY_KEY_LEN`], whitespace, control bytes,
/// DEL (`0x7f`), and non-ASCII bytes.
pub fn validate_idempotency_key(raw: &str) -> Result<&str, IdempotencyKeyError> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(IdempotencyKeyError::Empty);
    }
    if bytes.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(IdempotencyKeyError::TooLong {
            len: bytes.len(),
            max: MAX_IDEMPOTENCY_KEY_LEN,
        });
    }
    for (index, &b) in bytes.iter().enumerate() {
        if !(0x21..=0x7e).contains(&b) {
            return Err(IdempotencyKeyError::InvalidByte { index });
        }
    }
    Ok(raw)
}

fn longest_known_prefix(raw: &str) -> Option<&'static str> {
    let mut best: Option<&'static str> = None;
    for &prefix in ALL_ID_PREFIXES {
        if raw.starts_with(prefix) && best.is_none_or(|b| prefix.len() > b.len()) {
            best = Some(prefix);
        }
    }
    best
}

fn static_prefix(prefix: &str) -> &'static str {
    for &known in ALL_ID_PREFIXES {
        if known == prefix {
            return known;
        }
    }
    UNKNOWN_PREFIX
}

#[cfg(test)]
#[path = "id_test.rs"]
mod tests;
