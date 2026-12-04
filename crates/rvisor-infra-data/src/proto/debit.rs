//! Wire types, canonical account encoding, and constants for `Opcode::DictDebit` (`0x030B`).

use crate::error::DataError;
use crate::proto::{BinReader, BinWriter};

/// Fixed serialized byte length of a [`QuotaAccountValue`] stored in a `Dict` (`balance: i64` LE
/// followed by `total_debited: u64` LE).
pub const QUOTA_ACCOUNT_VALUE_LEN: usize = 16;

/// Maximum number of debit/credit items permitted in a single `DictDebit` batch.
pub const MAX_DICT_DEBIT_BATCH: usize = 4096;

/// Maximum permitted `account_key` byte length in a `DictDebitItem`.
pub const MAX_DICT_DEBIT_KEY_LEN: usize = 4096;

/// Minimum wire byte length of a single encoded [`DictDebitItem`]:
/// `key_len(4) + amount(8) + floor(8) + debit_id(16) + flags(1) = 37`.
pub const MIN_DICT_DEBIT_ITEM_WIRE_LEN: usize = 37;

/// Exact wire byte length of a single encoded [`DictDebitOutcome`]:
/// `status(1) + deduplicated(1) + crossed_floor(1) + exhausted(1) + prev_balance(8)
/// + new_balance(8) + actual_debited(8) + total_debited(8) = 36`.
pub const DICT_DEBIT_OUTCOME_WIRE_LEN: usize = 36;

/// `DictDebitItem::flags` bit 0: when `amount > 0` and `balance - amount < floor`, clamp the new
/// balance to `floor` (or keep `balance` unchanged if already `<= floor`) instead of rejecting
/// with [`DictDebitStatus::Insufficient`].
pub const DICT_DEBIT_FLAG_SATURATING: u8 = 0x01;

/// `DictDebitItem::flags` bit 1: if `account_key` does not exist in the dict, treat its initial
/// state as `(balance = 0, total_debited = 0)` and create it; otherwise return
/// [`DictDebitStatus::Missing`] without mutating.
pub const DICT_DEBIT_FLAG_CREATE_IF_MISSING: u8 = 0x02;

/// Mask of all defined [`DictDebitItem::flags`] bits. Unknown bits are rejected with
/// [`DataError::InvalidArgument`].
pub const KNOWN_DICT_DEBIT_FLAGS_MASK: u8 =
    DICT_DEBIT_FLAG_SATURATING | DICT_DEBIT_FLAG_CREATE_IF_MISSING;

/// Canonical 16-byte little-endian quota account value stored directly as a normal `Dict` value
/// under `account_key` so `DictGet`, `DictKeys`, `DictScan`, and `DictCas` interoperate directly.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct QuotaAccountValue {
    pub balance: i64,
    pub total_debited: u64,
}

impl QuotaAccountValue {
    #[inline]
    pub const fn new(balance: i64, total_debited: u64) -> Self {
        Self {
            balance,
            total_debited,
        }
    }

    /// Encode as 16 bytes little-endian: `balance.to_le_bytes() || total_debited.to_le_bytes()`.
    #[inline]
    pub const fn encode(&self) -> [u8; QUOTA_ACCOUNT_VALUE_LEN] {
        let b = self.balance.to_le_bytes();
        let t = self.total_debited.to_le_bytes();
        [
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], t[0], t[1], t[2], t[3], t[4], t[5],
            t[6], t[7],
        ]
    }

    /// Strict 16-byte little-endian decode. Rejects any other length with
    /// [`DataError::InvalidArgument`].
    #[inline]
    pub fn decode(bytes: &[u8]) -> Result<Self, DataError> {
        if bytes.len() != QUOTA_ACCOUNT_VALUE_LEN {
            return Err(DataError::InvalidArgument(format!(
                "invalid QuotaAccountValue length {}: expected {QUOTA_ACCOUNT_VALUE_LEN} bytes",
                bytes.len()
            )));
        }
        let balance = i64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let total_debited = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        Ok(Self {
            balance,
            total_debited,
        })
    }
}

/// Per-item outcome status for `Opcode::DictDebit` (`u8`).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DictDebitStatus {
    /// Balance updated (or zero-amount no-op on an existing account).
    Applied = 0,
    /// Strict debit refused because `balance - amount < floor`; balance unchanged.
    Insufficient = 1,
    /// Account absent and [`DICT_DEBIT_FLAG_CREATE_IF_MISSING`] was not set; balance unchanged.
    Missing = 2,
    /// Credit or debit would overflow `i64` balance or `u64` `total_debited`; balance unchanged.
    Overflow = 3,
}

impl DictDebitStatus {
    #[inline]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Applied),
            1 => Some(Self::Insufficient),
            2 => Some(Self::Missing),
            3 => Some(Self::Overflow),
            _ => None,
        }
    }
}

/// One debit, credit, or balance-query item inside a `DictDebit` (`0x030B`) batch request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictDebitItem {
    /// Non-empty key in the target `Dict` (`<= 4096` bytes).
    pub account_key: Vec<u8>,
    /// Positive = debit, negative = credit/top-up, zero = balance query / touch.
    pub amount: i64,
    /// Minimum allowed balance for debits (typically `0`).
    pub floor: i64,
    /// `0` = non-idempotent (skip dedup table); non-zero = exact-once idempotency key scoped by
    /// `(account_key, debit_id)`.
    pub debit_id: u128,
    /// Bitmask of [`DICT_DEBIT_FLAG_SATURATING`] and [`DICT_DEBIT_FLAG_CREATE_IF_MISSING`].
    pub flags: u8,
}

impl DictDebitItem {
    /// Validate `account_key` bounds and known flag bits.
    pub fn validate(&self) -> Result<(), DataError> {
        if self.account_key.is_empty() {
            return Err(DataError::InvalidArgument(
                "DictDebit account_key must not be empty".into(),
            ));
        }
        if self.account_key.len() > MAX_DICT_DEBIT_KEY_LEN {
            return Err(DataError::InvalidArgument(format!(
                "DictDebit account_key length {} exceeds max {MAX_DICT_DEBIT_KEY_LEN}",
                self.account_key.len()
            )));
        }
        if self.flags & !KNOWN_DICT_DEBIT_FLAGS_MASK != 0 {
            return Err(DataError::InvalidArgument(format!(
                "unknown DictDebit item flags 0x{:02x}",
                self.flags & !KNOWN_DICT_DEBIT_FLAGS_MASK
            )));
        }
        Ok(())
    }

    #[inline]
    pub fn encode(&self, w: &mut BinWriter) {
        w.write_bytes(&self.account_key);
        w.write_i64(self.amount);
        w.write_i64(self.floor);
        w.write_u128(self.debit_id);
        w.write_u8(self.flags);
    }

    #[inline]
    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let account_key = r.read_bytes_vec()?;
        let amount = r.read_i64()?;
        let floor = r.read_i64()?;
        let debit_id = r.read_u128()?;
        let flags = r.read_u8()?;
        Ok(Self {
            account_key,
            amount,
            floor,
            debit_id,
            flags,
        })
    }
}

/// Per-item result returned in a [`DictDebitResp`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DictDebitOutcome {
    pub status: DictDebitStatus,
    pub deduplicated: bool,
    /// `true` iff this applied debit transitioned `prev_balance > floor && new_balance <= floor`.
    pub crossed_floor: bool,
    /// `true` iff the account exists and `new_balance <= floor`.
    pub exhausted: bool,
    pub prev_balance: i64,
    pub new_balance: i64,
    /// Non-negative amount actually deducted on a debit (`0` on credit, rejection, or missing).
    pub actual_debited: i64,
    pub total_debited: u64,
}

impl DictDebitOutcome {
    #[inline]
    pub fn encode(&self, w: &mut BinWriter) {
        w.write_u8(self.status as u8);
        w.write_u8(u8::from(self.deduplicated));
        w.write_u8(u8::from(self.crossed_floor));
        w.write_u8(u8::from(self.exhausted));
        w.write_i64(self.prev_balance);
        w.write_i64(self.new_balance);
        w.write_i64(self.actual_debited);
        w.write_u64(self.total_debited);
    }

    #[inline]
    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let raw_status = r.read_u8()?;
        let status = DictDebitStatus::from_u8(raw_status).ok_or_else(|| {
            DataError::InvalidFrame(format!("invalid DictDebitStatus {raw_status}"))
        })?;
        let deduplicated = r.read_bool_u8("deduplicated")?;
        let crossed_floor = r.read_bool_u8("crossed_floor")?;
        let exhausted = r.read_bool_u8("exhausted")?;
        let prev_balance = r.read_i64()?;
        let new_balance = r.read_i64()?;
        let actual_debited = r.read_i64()?;
        let total_debited = r.read_u64()?;
        Ok(Self {
            status,
            deduplicated,
            crossed_floor,
            exhausted,
            prev_balance,
            new_balance,
            actual_debited,
            total_debited,
        })
    }
}

/// Wire response payload for `Opcode::DictDebit` (`0x030B`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictDebitResp {
    /// Dict version after applying the batch (unchanged if no item mutated the dict).
    pub version: u64,
    pub outcomes: Vec<DictDebitOutcome>,
}

impl DictDebitResp {
    pub fn encode(&self, w: &mut BinWriter) {
        w.reserve(12 + self.outcomes.len() * DICT_DEBIT_OUTCOME_WIRE_LEN);
        w.write_u64(self.version);
        w.write_u32(self.outcomes.len() as u32);
        for outcome in &self.outcomes {
            outcome.encode(w);
        }
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let version = r.read_u64()?;
        let count = r.read_checked_count(DICT_DEBIT_OUTCOME_WIRE_LEN)?;
        let mut outcomes = Vec::with_capacity(count);
        for _ in 0..count {
            outcomes.push(DictDebitOutcome::decode(r)?);
        }
        Ok(Self { version, outcomes })
    }
}
