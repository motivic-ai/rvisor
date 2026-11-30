//! Standard 5-field UTC cron expression parser, deterministic firing engine,
//! tenant-isolated [`CronTriggerStore`], and `/v1/triggers/cron` HTTP handlers
//! (Roadmap Step 4; Part of #216 / #210).
//!
//! Design highlights:
//! - Pure Rust, `#![forbid(unsafe_code)]`, zero external dependencies.
//! - Standard 5-field UTC cron (`minute hour day_of_month month day_of_week`),
//!   with Vixie DOM/DOW union semantics when both are restricted and proper
//!   Gregorian leap-year calendar arithmetic.
//! - Orthogonal `at_least_once` (default `true`) and `cancel_existing_run`
//!   (default `false`) delivery/concurrency controls.
//! - Every planned firing derives its idempotent `RequestId` via
//!   [`rvisor_protocol::deterministic_cron_firing_id`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_protocol::{RequestId, TenantId, deterministic_cron_firing_id};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, DEFAULT_TENANT_ID, get_non_null, now_unix_ms};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::tenancy::AuthIdentity;

/// Upper bound on missed firings returned by a single [`CronExpr::due_firings`]
/// call when `at_least_once == true`, preventing unbounded memory growth after
/// a multi-year clock jump or outage.
pub const MAX_CATCHUP_FIRINGS: usize = 1000;

/// Maximum Gregorian year span searched by [`CronExpr::next_firing_after`] and
/// [`CronExpr::prev_firing_at_or_before`]. 400 years is one exact Gregorian
/// calendar cycle (146,097 days = 20,871 whole weeks).
const MAX_SEARCH_YEARS: i64 = 400;

/// Maximum length of a trigger name (DNS-label shaped, `[a-z0-9-]`).
pub const MAX_TRIGGER_NAME_LEN: usize = 63;

/// Maximum length in bytes of a cron expression string.
pub const MAX_CRON_EXPR_LEN: usize = 256;

/// Maximum length in bytes of `target_function`, `target_image` or `spec_digest`.
pub const MAX_CRON_TARGET_LEN: usize = 512;

/// Maximum number of cron triggers one tenant may hold. Every planner tick walks
/// all enabled triggers under one lock, so the registry is bounded per tenant.
pub const MAX_CRON_TRIGGERS_PER_TENANT: usize = 1024;

// ============================================================================
// 1. Error Type
// ============================================================================

/// Error returned by [`CronExpr::parse`] and [`CronTriggerStore`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CronError {
    /// Invalid cron expression syntax, trigger name, or request field (`400`).
    InvalidInput(String),
    /// Duplicate `(tenant_id, name)` trigger already exists (`409`).
    AlreadyExists { tenant_id: TenantId, name: String },
    /// Trigger does not exist for the requested tenant (`404`).
    NotFound { tenant_id: TenantId, name: String },
    /// The tenant already holds [`MAX_CRON_TRIGGERS_PER_TENANT`] triggers (`403 quota_exceeded`).
    QuotaExceeded { tenant_id: TenantId, limit: usize },
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::AlreadyExists { tenant_id, name } => {
                write!(
                    f,
                    "cron trigger `{name}` already exists for tenant {tenant_id}"
                )
            }
            Self::NotFound { name, .. } => {
                write!(f, "cron trigger `{name}` not found")
            }
            Self::QuotaExceeded { tenant_id, limit } => {
                write!(
                    f,
                    "tenant {tenant_id} already holds the maximum of {limit} cron triggers"
                )
            }
        }
    }
}

impl std::error::Error for CronError {}

// ============================================================================
// 2. Standard 5-Field UTC Cron Expression Parser & Schedule Evaluator
// ============================================================================

/// Parsed 5-field UTC cron schedule (`minute hour dom month dow`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronExpr {
    /// Bit `m` (`0..=59`) set iff minute `m` matches.
    minutes: u64,
    /// Bit `h` (`0..=23`) set iff hour `h` matches.
    hours: u32,
    /// Bit `d` (`1..=31`) set iff day-of-month `d` matches.
    days_of_month: u32,
    /// Bit `m` (`1..=12`) set iff month `m` matches.
    months: u16,
    /// Bit `w` (`0..=6`, Sunday = `0`) set iff day-of-week `w` matches.
    days_of_week: u8,
    /// `true` iff the day-of-month field starts with `*` (`*`, `*/N`), as in
    /// Vixie cron / cronie (`DOM_STAR`).
    dom_wildcard: bool,
    /// `true` iff the day-of-week field starts with `*` (`*`, `*/N`), as in
    /// Vixie cron / cronie (`DOW_STAR`).
    dow_wildcard: bool,
}

impl CronExpr {
    /// Parse a standard 5-field UTC cron expression:
    /// `minute (0-59) hour (0-23) day_of_month (1-31) month (1-12) day_of_week (0-6, 7=Sun)`.
    pub fn parse(raw: &str) -> Result<Self, CronError> {
        if raw.is_empty() {
            return Err(CronError::InvalidInput(
                "cron expression must not be empty".to_owned(),
            ));
        }
        if raw.len() > MAX_CRON_EXPR_LEN {
            return Err(CronError::InvalidInput(format!(
                "cron expression must be at most {MAX_CRON_EXPR_LEN} bytes"
            )));
        }
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f || !b.is_ascii()) {
            return Err(CronError::InvalidInput(
                "cron expression must contain only printable ASCII characters".to_owned(),
            ));
        }
        let fields: Vec<&str> = raw.split(' ').filter(|s| !s.is_empty()).collect();
        if fields.len() != 5 {
            return Err(CronError::InvalidInput(format!(
                "cron expression must have exactly 5 fields (minute hour dom month dow), got {}",
                fields.len()
            )));
        }

        let minutes = parse_field_mask(fields[0], 0, 59, false, "minute")?;
        let hours = parse_field_mask(fields[1], 0, 23, false, "hour")? as u32;
        let dom_wildcard = fields[2].starts_with('*');
        let days_of_month = parse_field_mask(fields[2], 1, 31, false, "day_of_month")? as u32;
        let months = parse_field_mask(fields[3], 1, 12, false, "month")? as u16;
        let dow_wildcard = fields[4].starts_with('*');
        let days_of_week = parse_field_mask(fields[4], 0, 6, true, "day_of_week")? as u8;

        Ok(Self {
            minutes,
            hours,
            days_of_month,
            months,
            days_of_week,
            dom_wildcard,
            dow_wildcard,
        })
    }

    #[inline]
    fn matches_minute(&self, minute: u8) -> bool {
        (self.minutes & (1u64 << minute)) != 0
    }

    #[inline]
    fn matches_hour(&self, hour: u8) -> bool {
        (self.hours & (1u32 << hour)) != 0
    }

    #[inline]
    fn matches_month(&self, month: u8) -> bool {
        (self.months & (1u16 << month)) != 0
    }

    /// Vixie cron / cronie DOM/DOW semantics:
    /// - When both DOM and DOW are restricted (neither field starts with `*`),
    ///   either matching suffices (union).
    /// - When either field starts with `*` (`*` or `*/N`), both masks must match.
    #[inline]
    fn matches_day(&self, day: u8, dow: u8) -> bool {
        let dom_ok = (self.days_of_month & (1u32 << day)) != 0;
        let dow_ok = (self.days_of_week & (1u8 << dow)) != 0;
        if !self.dom_wildcard && !self.dow_wildcard {
            dom_ok || dow_ok
        } else {
            dom_ok && dow_ok
        }
    }

    fn next_minute_from(&self, min_inclusive: u8) -> Option<u8> {
        (min_inclusive..=59).find(|&m| self.matches_minute(m))
    }

    fn prev_minute_from(&self, max_inclusive: u8) -> Option<u8> {
        (0..=max_inclusive).rev().find(|&m| self.matches_minute(m))
    }

    fn next_hour_from(&self, min_inclusive: u8) -> Option<u8> {
        (min_inclusive..=23).find(|&h| self.matches_hour(h))
    }

    fn prev_hour_from(&self, max_inclusive: u8) -> Option<u8> {
        (0..=max_inclusive).rev().find(|&h| self.matches_hour(h))
    }

    fn next_month_from(&self, min_inclusive: u8) -> Option<u8> {
        (min_inclusive..=12).find(|&m| self.matches_month(m))
    }

    fn prev_month_from(&self, max_inclusive: u8) -> Option<u8> {
        (1..=max_inclusive).rev().find(|&m| self.matches_month(m))
    }

    /// Compute the next matching UTC minute boundary strictly after `unix_sec`.
    ///
    /// Returns `None` if no valid Gregorian calendar date matches within a full
    /// 400-year cycle (for example `0 0 31 2 *`) or if the timestamp overflows `u64`.
    pub fn next_firing_after(&self, unix_sec: u64) -> Option<u64> {
        let start_sec = unix_sec.checked_sub(unix_sec % 60)?.checked_add(60)?;
        let (mut year, mut month, mut day, mut hour, mut minute, _) = unix_sec_to_utc(start_sec);
        let max_year = year.saturating_add(MAX_SEARCH_YEARS);

        while year <= max_year {
            if !self.matches_month(month) {
                if let Some(next_m) = self.next_month_from(month + 1) {
                    month = next_m;
                } else {
                    year += 1;
                    month = self.next_month_from(1)?;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let dim = days_in_month(year, month);
            if day > dim {
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let dow = day_of_week_utc(year, month, day);
            if !self.matches_day(day, dow) {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            }

            if !self.matches_hour(hour) {
                if let Some(next_h) = self.next_hour_from(hour + 1) {
                    hour = next_h;
                    minute = 0;
                } else {
                    day += 1;
                    hour = 0;
                    minute = 0;
                }
                continue;
            }

            if !self.matches_minute(minute) {
                if let Some(next_m) = self.next_minute_from(minute + 1) {
                    minute = next_m;
                } else {
                    minute = 0;
                    if hour < 23 {
                        hour += 1;
                    } else {
                        day += 1;
                        hour = 0;
                    }
                }
                continue;
            }

            return utc_to_unix_sec(year, month, day, hour, minute);
        }

        None
    }

    /// Compute the most recent matching UTC minute boundary at or before `unix_sec`.
    pub fn prev_firing_at_or_before(&self, unix_sec: u64) -> Option<u64> {
        let start_sec = unix_sec - (unix_sec % 60);
        let (mut year, mut month, mut day, mut hour, mut minute, _) = unix_sec_to_utc(start_sec);
        let min_year = (year - MAX_SEARCH_YEARS).max(1970);

        while year >= min_year {
            if !self.matches_month(month) {
                if month > 1
                    && let Some(prev_m) = self.prev_month_from(month - 1)
                {
                    month = prev_m;
                } else {
                    year -= 1;
                    if year < min_year {
                        return None;
                    }
                    month = self.prev_month_from(12)?;
                }
                day = days_in_month(year, month);
                hour = 23;
                minute = 59;
                continue;
            }

            let dim = days_in_month(year, month);
            if day > dim {
                day = dim;
                hour = 23;
                minute = 59;
            }

            let dow = day_of_week_utc(year, month, day);
            if !self.matches_day(day, dow) {
                if day > 1 {
                    day -= 1;
                } else if month > 1 {
                    month -= 1;
                    day = days_in_month(year, month);
                } else {
                    year -= 1;
                    month = 12;
                    day = 31;
                }
                hour = 23;
                minute = 59;
                continue;
            }

            if !self.matches_hour(hour) {
                if hour > 0
                    && let Some(prev_h) = self.prev_hour_from(hour - 1)
                {
                    hour = prev_h;
                    minute = 59;
                } else {
                    if day > 1 {
                        day -= 1;
                    } else if month > 1 {
                        month -= 1;
                        day = days_in_month(year, month);
                    } else {
                        year -= 1;
                        month = 12;
                        day = 31;
                    }
                    hour = 23;
                    minute = 59;
                }
                continue;
            }

            if !self.matches_minute(minute) {
                if minute > 0
                    && let Some(prev_m) = self.prev_minute_from(minute - 1)
                {
                    minute = prev_m;
                } else {
                    minute = 59;
                    if hour > 0 {
                        hour -= 1;
                    } else {
                        if day > 1 {
                            day -= 1;
                        } else if month > 1 {
                            month -= 1;
                            day = days_in_month(year, month);
                        } else {
                            year -= 1;
                            month = 12;
                            day = 31;
                        }
                        hour = 23;
                    }
                }
                continue;
            }

            return utc_to_unix_sec(year, month, day, hour, minute);
        }

        None
    }

    /// Compute scheduled UTC minute boundaries due in `(last_evaluated_unix_sec, now_unix_sec]`.
    ///
    /// - When `at_least_once == true`: returns every missed boundary in chronological
    ///   order, capped at [`MAX_CATCHUP_FIRINGS`].
    /// - When `at_least_once == false`: returns at most the single most recent scheduled
    ///   boundary in `(last_evaluated_unix_sec, now_unix_sec]`, skipping missed intermediate ticks.
    pub fn due_firings(
        &self,
        last_evaluated_unix_sec: u64,
        now_unix_sec: u64,
        at_least_once: bool,
    ) -> Vec<u64> {
        if now_unix_sec <= last_evaluated_unix_sec {
            return Vec::new();
        }
        if !at_least_once {
            return match self.prev_firing_at_or_before(now_unix_sec) {
                Some(ts) if ts > last_evaluated_unix_sec => vec![ts],
                _ => Vec::new(),
            };
        }

        let mut out = Vec::new();
        let mut cursor = last_evaluated_unix_sec;
        while out.len() < MAX_CATCHUP_FIRINGS {
            match self.next_firing_after(cursor) {
                Some(ts) if ts <= now_unix_sec => {
                    out.push(ts);
                    cursor = ts;
                }
                _ => break,
            }
        }
        out
    }
}

fn parse_field_mask(
    field: &str,
    min: u8,
    max: u8,
    allow_sunday_7: bool,
    field_name: &str,
) -> Result<u64, CronError> {
    if field.is_empty() {
        return Err(CronError::InvalidInput(format!(
            "empty cron {field_name} field"
        )));
    }
    let mut mask = 0u64;
    for part in field.split(',') {
        if part.is_empty() {
            return Err(CronError::InvalidInput(format!(
                "empty list item in cron {field_name} field `{field}`"
            )));
        }
        mask |= parse_item_mask(part, min, max, allow_sunday_7, field_name)?;
    }
    if mask == 0 {
        return Err(CronError::InvalidInput(format!(
            "cron {field_name} field `{field}` matched no values"
        )));
    }
    Ok(mask)
}

fn parse_item_mask(
    item: &str,
    min: u8,
    max: u8,
    allow_sunday_7: bool,
    field_name: &str,
) -> Result<u64, CronError> {
    let (base, step) = if let Some((lhs, rhs)) = item.split_once('/') {
        if rhs.contains('/') || rhs.is_empty() || !rhs.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CronError::InvalidInput(format!(
                "invalid step in cron {field_name} item `{item}`"
            )));
        }
        let step_val = rhs.parse::<u32>().map_err(|_| {
            CronError::InvalidInput(format!("invalid step in cron {field_name} item `{item}`"))
        })?;
        if step_val == 0 {
            return Err(CronError::InvalidInput(format!(
                "step must be >= 1 in cron {field_name} item `{item}`"
            )));
        }
        (lhs, Some(step_val))
    } else {
        (item, None)
    };

    let (start, end) = if base == "*" {
        (min, max)
    } else if let Some((lo_s, hi_s)) = base.split_once('-') {
        if hi_s.contains('-') {
            return Err(CronError::InvalidInput(format!(
                "invalid range in cron {field_name} item `{item}`"
            )));
        }
        let lo = parse_field_value(lo_s, min, max, allow_sunday_7, field_name)?;
        let hi = parse_field_value(hi_s, min, max, allow_sunday_7, field_name)?;
        if lo > hi {
            return Err(CronError::InvalidInput(format!(
                "inverted range `{base}` in cron {field_name} field"
            )));
        }
        (lo, hi)
    } else {
        if step.is_some() {
            return Err(CronError::InvalidInput(format!(
                "step requires `*` or range `N-M` in cron {field_name} item `{item}`"
            )));
        }
        let v = parse_field_value(base, min, max, allow_sunday_7, field_name)?;
        let bit = if allow_sunday_7 && v == 7 { 0 } else { v };
        return Ok(1u64 << bit);
    };

    let step_u32 = step.unwrap_or(1);
    let mut mask = 0u64;
    let mut v = u32::from(start);
    let end_u32 = u32::from(end);
    while v <= end_u32 {
        let bit = if allow_sunday_7 && v == 7 { 0 } else { v };
        mask |= 1u64 << bit;
        match v.checked_add(step_u32) {
            Some(next) => v = next,
            None => break,
        }
    }
    Ok(mask)
}

fn parse_field_value(
    raw: &str,
    min: u8,
    max: u8,
    allow_sunday_7: bool,
    field_name: &str,
) -> Result<u8, CronError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CronError::InvalidInput(format!(
            "invalid value `{raw}` in cron {field_name} field"
        )));
    }
    let val = raw.parse::<u8>().map_err(|_| {
        CronError::InvalidInput(format!(
            "out-of-range value `{raw}` in cron {field_name} field"
        ))
    })?;
    let effective_max = if allow_sunday_7 { 7 } else { max };
    if val < min || val > effective_max {
        return Err(CronError::InvalidInput(format!(
            "value {val} out of range {min}..={effective_max} in cron {field_name} field"
        )));
    }
    Ok(val)
}

// ----------------------------------------------------------------------------
// Pure-Rust Gregorian UTC Calendar Helpers (Howard Hinnant's civil algorithms)
// ----------------------------------------------------------------------------

#[inline]
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

#[inline]
fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Convert `unix_sec` to `(year, month 1..=12, day 1..=31, hour 0..=23, minute 0..=59, dow 0..=6)`.
fn unix_sec_to_utc(unix_sec: u64) -> (i64, u8, u8, u8, u8, u8) {
    let days = (unix_sec / 86_400) as i64;
    let secs_of_day = (unix_sec % 86_400) as u32;
    let hour = (secs_of_day / 3_600) as u8;
    let minute = ((secs_of_day % 3_600) / 60) as u8;
    let dow = (days + 4).rem_euclid(7) as u8; // 1970-01-01 was Thursday (4)

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, minute, dow)
}

#[inline]
fn days_from_civil(year: i64, month: u8, day: u8) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[inline]
fn day_of_week_utc(year: i64, month: u8, day: u8) -> u8 {
    (days_from_civil(year, month, day) + 4).rem_euclid(7) as u8
}

fn utc_to_unix_sec(year: i64, month: u8, day: u8, hour: u8, minute: u8) -> Option<u64> {
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3_600)?
        .checked_add(u64::from(minute) * 60)
}

// ============================================================================
// 3. CronTriggerStore & Deterministic Firing Planner
// ============================================================================

/// Stored metadata for a tenant-scoped cron trigger.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronTriggerRecord {
    pub schedule_id: u64,
    pub tenant_id: TenantId,
    pub name: String,
    pub expr: String,
    pub target_function: Option<String>,
    pub target_image: Option<String>,
    pub spec_digest: Option<String>,
    pub at_least_once: bool,
    pub cancel_existing_run: bool,
    pub enabled: bool,
    pub next_firing_unix_sec: Option<u64>,
    pub last_fired_unix_sec: Option<u64>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

/// Parameters for creating a new cron trigger in [`CronTriggerStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronTriggerSpec {
    pub name: String,
    pub expr: String,
    pub target_function: Option<String>,
    pub target_image: Option<String>,
    pub spec_digest: Option<String>,
    pub at_least_once: bool,
    pub cancel_existing_run: bool,
    pub enabled: bool,
}

/// Partial update applied atomically by [`CronTriggerStore::update`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CronTriggerPatch {
    pub expr: Option<String>,
    pub target_function: Option<Option<String>>,
    pub target_image: Option<Option<String>>,
    pub spec_digest: Option<Option<String>>,
    pub at_least_once: Option<bool>,
    pub cancel_existing_run: Option<bool>,
    pub enabled: Option<bool>,
}

/// One deterministic cron firing planned by [`CronTriggerStore::plan_due_firings`],
/// ready for idempotent submission to `rvisor-infra-log` with `firing_request_id`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedCronFiring {
    pub schedule_id: u64,
    pub tenant_id: TenantId,
    pub name: String,
    pub scheduled_unix_sec: u64,
    pub firing_request_id: RequestId,
    pub cancel_existing_run: bool,
    pub target_function: Option<String>,
    pub target_image: Option<String>,
    pub spec_digest: Option<String>,
}

struct StoredCronTrigger {
    record: CronTriggerRecord,
    parsed: CronExpr,
    last_evaluated_unix_sec: u64,
}

struct StoreInner {
    next_schedule_id: u64,
    triggers: BTreeMap<(TenantId, String), StoredCronTrigger>,
}

impl Default for StoreInner {
    fn default() -> Self {
        Self {
            next_schedule_id: 1,
            triggers: BTreeMap::new(),
        }
    }
}

/// Thread-safe, tenant-isolated registry of cron triggers and deterministic firing planner.
#[derive(Clone, Default)]
pub struct CronTriggerStore {
    inner: Arc<RwLock<StoreInner>>,
}

impl fmt::Debug for CronTriggerStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.read().map(|g| g.triggers.len()).unwrap_or(0);
        f.debug_struct("CronTriggerStore")
            .field("triggers", &count)
            .finish()
    }
}

impl CronTriggerStore {
    /// Construct an empty [`CronTriggerStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new cron trigger for `tenant_id` using the current wall clock.
    pub fn create(
        &self,
        tenant_id: TenantId,
        spec: CronTriggerSpec,
    ) -> Result<CronTriggerRecord, CronError> {
        self.create_at(tenant_id, spec, now_unix_ms())
    }

    /// Create a new cron trigger for `tenant_id` at an explicit timestamp (ms).
    pub fn create_at(
        &self,
        tenant_id: TenantId,
        spec: CronTriggerSpec,
        now_ms: u64,
    ) -> Result<CronTriggerRecord, CronError> {
        if tenant_id == 0 {
            return Err(CronError::InvalidInput(
                "tenant_id must be non-zero".to_owned(),
            ));
        }
        validate_trigger_name(&spec.name)?;
        let (expr_str, parsed) = parse_trigger_expr(&spec.expr)?;
        let target_function = normalize_optional_target(spec.target_function, "target_function")?;
        let target_image = normalize_optional_target(spec.target_image, "target_image")?;
        let spec_digest = normalize_optional_target(spec.spec_digest, "spec_digest")?;
        validate_has_target(&target_function, &target_image, &spec_digest)?;

        let now_sec = now_ms / 1000;
        let upcoming = require_fires(&parsed, now_sec)?;
        let next_firing_unix_sec = spec.enabled.then_some(upcoming);

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, spec.name.clone());
        if guard.triggers.contains_key(&key) {
            return Err(CronError::AlreadyExists {
                tenant_id,
                name: spec.name,
            });
        }
        let held = guard
            .triggers
            .range((tenant_id, String::new())..)
            .take_while(|((tid, _), _)| *tid == tenant_id)
            .count();
        if held >= MAX_CRON_TRIGGERS_PER_TENANT {
            return Err(CronError::QuotaExceeded {
                tenant_id,
                limit: MAX_CRON_TRIGGERS_PER_TENANT,
            });
        }

        let schedule_id = guard.next_schedule_id;
        guard.next_schedule_id = guard
            .next_schedule_id
            .checked_add(1)
            .ok_or_else(|| CronError::InvalidInput("schedule_id counter exhausted".to_owned()))?;

        let record = CronTriggerRecord {
            schedule_id,
            tenant_id,
            name: spec.name,
            expr: expr_str,
            target_function,
            target_image,
            spec_digest,
            at_least_once: spec.at_least_once,
            cancel_existing_run: spec.cancel_existing_run,
            enabled: spec.enabled,
            next_firing_unix_sec,
            last_fired_unix_sec: None,
            created_at_unix_ms: now_ms,
            updated_at_unix_ms: now_ms,
        };
        guard.triggers.insert(
            key,
            StoredCronTrigger {
                record: record.clone(),
                parsed,
                last_evaluated_unix_sec: now_sec,
            },
        );
        Ok(record)
    }

    /// Look up one trigger belonging to `tenant_id`. Returns `None` if absent or owned by
    /// another tenant (zero cross-tenant existence oracle).
    pub fn get(&self, tenant_id: TenantId, name: &str) -> Option<CronTriggerRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .get(&(tenant_id, name.to_owned()))
            .map(|s| s.record.clone())
    }

    /// List triggers deterministically sorted by `(tenant_id, name)`.
    /// When `tenant_filter` is `Some(tid)`, returns only triggers owned by `tid`.
    pub fn list(&self, tenant_filter: Option<TenantId>) -> Vec<CronTriggerRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .values()
            .filter(|s| tenant_filter.is_none_or(|tid| s.record.tenant_id == tid))
            .map(|s| s.record.clone())
            .collect()
    }

    /// Atomically update a trigger belonging to `tenant_id` using the current wall clock.
    pub fn update(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: CronTriggerPatch,
    ) -> Result<CronTriggerRecord, CronError> {
        self.update_at(tenant_id, name, patch, now_unix_ms())
    }

    /// Atomically update a trigger belonging to `tenant_id` at an explicit timestamp (ms).
    pub fn update_at(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: CronTriggerPatch,
        now_ms: u64,
    ) -> Result<CronTriggerRecord, CronError> {
        let new_expr = match patch.expr {
            Some(raw) => {
                let (trimmed, parsed) = parse_trigger_expr(&raw)?;
                require_fires(&parsed, now_ms / 1000)?;
                Some((trimmed, parsed))
            }
            None => None,
        };
        let new_target_function = match patch.target_function {
            Some(opt) => Some(normalize_optional_target(opt, "target_function")?),
            None => None,
        };
        let new_target_image = match patch.target_image {
            Some(opt) => Some(normalize_optional_target(opt, "target_image")?),
            None => None,
        };
        let new_spec_digest = match patch.spec_digest {
            Some(opt) => Some(normalize_optional_target(opt, "spec_digest")?),
            None => None,
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.triggers.get_mut(&(tenant_id, name.to_owned())) else {
            return Err(CronError::NotFound {
                tenant_id,
                name: name.to_owned(),
            });
        };

        let eff_fn = new_target_function
            .as_ref()
            .unwrap_or(&entry.record.target_function);
        let eff_img = new_target_image
            .as_ref()
            .unwrap_or(&entry.record.target_image);
        let eff_spec = new_spec_digest
            .as_ref()
            .unwrap_or(&entry.record.spec_digest);
        validate_has_target(eff_fn, eff_img, eff_spec)?;

        let now_sec = now_ms / 1000;
        let was_enabled = entry.record.enabled;
        let mut schedule_changed = false;

        if let Some((expr_str, parsed)) = new_expr {
            entry.record.expr = expr_str;
            entry.parsed = parsed;
            schedule_changed = true;
        }
        if let Some(v) = new_target_function {
            entry.record.target_function = v;
        }
        if let Some(v) = new_target_image {
            entry.record.target_image = v;
        }
        if let Some(v) = new_spec_digest {
            entry.record.spec_digest = v;
        }
        if let Some(v) = patch.at_least_once {
            entry.record.at_least_once = v;
        }
        if let Some(v) = patch.cancel_existing_run {
            entry.record.cancel_existing_run = v;
        }
        if let Some(v) = patch.enabled {
            entry.record.enabled = v;
        }

        // A new schedule, or re-enabling, starts afresh from `now`: slots missed
        // while disabled or under the old expression are not caught up. The
        // cursor never moves backwards, so a slot already handed out by
        // `plan_due_firings` (whose clock may run ahead of this one) is never
        // planned twice.
        if schedule_changed || (!was_enabled && entry.record.enabled) {
            entry.last_evaluated_unix_sec = entry.last_evaluated_unix_sec.max(now_sec);
        }
        entry.record.next_firing_unix_sec = if entry.record.enabled {
            entry
                .parsed
                .next_firing_after(entry.last_evaluated_unix_sec.max(now_sec))
        } else {
            None
        };
        entry.record.updated_at_unix_ms = now_ms;
        Ok(entry.record.clone())
    }

    /// Delete a trigger belonging to `tenant_id`. Returns `true` iff it existed.
    pub fn delete(&self, tenant_id: TenantId, name: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .remove(&(tenant_id, name.to_owned()))
            .is_some()
    }

    /// Evaluate all enabled triggers up to `now_unix_sec`, returning every due
    /// [`PlannedCronFiring`] with its deterministic [`RequestId`] and advancing
    /// `last_fired_unix_sec` / `next_firing_unix_sec` atomically.
    pub fn plan_due_firings(&self, now_unix_sec: u64) -> Vec<PlannedCronFiring> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut planned = Vec::new();

        for entry in guard.triggers.values_mut() {
            if !entry.record.enabled {
                continue;
            }
            if now_unix_sec <= entry.last_evaluated_unix_sec {
                continue;
            }

            let due = entry.parsed.due_firings(
                entry.last_evaluated_unix_sec,
                now_unix_sec,
                entry.record.at_least_once,
            );
            let hit_cap = entry.record.at_least_once && due.len() == MAX_CATCHUP_FIRINGS;

            if let Some(&last_ts) = due.last() {
                for ts in due {
                    planned.push(PlannedCronFiring {
                        schedule_id: entry.record.schedule_id,
                        tenant_id: entry.record.tenant_id,
                        name: entry.record.name.clone(),
                        scheduled_unix_sec: ts,
                        firing_request_id: deterministic_cron_firing_id(
                            entry.record.schedule_id,
                            ts,
                        ),
                        cancel_existing_run: entry.record.cancel_existing_run,
                        target_function: entry.record.target_function.clone(),
                        target_image: entry.record.target_image.clone(),
                        spec_digest: entry.record.spec_digest.clone(),
                    });
                }
                entry.record.last_fired_unix_sec = Some(last_ts);
                entry.last_evaluated_unix_sec = if hit_cap { last_ts } else { now_unix_sec };
            } else {
                entry.last_evaluated_unix_sec = now_unix_sec;
            }

            entry.record.next_firing_unix_sec = entry
                .parsed
                .next_firing_after(entry.last_evaluated_unix_sec);
        }

        planned
    }
}

fn validate_trigger_name(name: &str) -> Result<(), CronError> {
    if name.is_empty() || name.len() > MAX_TRIGGER_NAME_LEN {
        return Err(CronError::InvalidInput(format!(
            "trigger name must be 1..={MAX_TRIGGER_NAME_LEN} characters"
        )));
    }
    let bytes = name.as_bytes();
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(CronError::InvalidInput(
            "trigger name must start and end with `[a-z0-9]`".to_owned(),
        ));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(CronError::InvalidInput(
            "trigger name may contain only `[a-z0-9-]`".to_owned(),
        ));
    }
    Ok(())
}

/// Bound the expression as submitted (before trimming, so padding cannot slip
/// past [`MAX_CRON_EXPR_LEN`]) and parse its trimmed form.
fn parse_trigger_expr(raw: &str) -> Result<(String, CronExpr), CronError> {
    if raw.len() > MAX_CRON_EXPR_LEN {
        return Err(CronError::InvalidInput(format!(
            "cron expression must be at most {MAX_CRON_EXPR_LEN} bytes"
        )));
    }
    let trimmed = raw.trim();
    Ok((trimmed.to_owned(), CronExpr::parse(trimmed)?))
}

/// Reject expressions that are syntactically valid but name no real calendar
/// instant (for example `0 0 31 2 *`) so the planner never carries dead triggers.
fn require_fires(parsed: &CronExpr, now_sec: u64) -> Result<u64, CronError> {
    parsed.next_firing_after(now_sec).ok_or_else(|| {
        CronError::InvalidInput(
            "cron expression never fires (no matching calendar date in a 400-year cycle)"
                .to_owned(),
        )
    })
}

fn normalize_optional_target(
    value: Option<String>,
    field: &str,
) -> Result<Option<String>, CronError> {
    match value {
        None => Ok(None),
        Some(raw) => {
            if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(CronError::InvalidInput(format!(
                    "`{field}` must not contain control characters"
                )));
            }
            if raw.len() > MAX_CRON_TARGET_LEN {
                return Err(CronError::InvalidInput(format!(
                    "`{field}` must be at most {MAX_CRON_TARGET_LEN} bytes"
                )));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CronError::InvalidInput(format!(
                    "`{field}` must not be empty when specified"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

fn validate_has_target(
    target_function: &Option<String>,
    target_image: &Option<String>,
    spec_digest: &Option<String>,
) -> Result<(), CronError> {
    if target_function.is_none() && target_image.is_none() && spec_digest.is_none() {
        return Err(CronError::InvalidInput(
            "at least one of `target_function`, `target_image`, or `spec_digest` must be specified"
                .to_owned(),
        ));
    }
    Ok(())
}

// ============================================================================
// 4. HTTP Handlers: `/v1/triggers/cron` and `/v1/internal/triggers/cron`
// ============================================================================

/// Dispatch `/v1/triggers/cron` and `/v1/triggers/cron/<name>`.
pub(crate) fn dispatch_cron_triggers(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/triggers/cron" {
        return match req.method.as_str() {
            "POST" => handle_create_cron(req, auth, state),
            "GET" | "HEAD" => handle_list_cron(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    if let Some(name) = req.path.strip_prefix("/v1/triggers/cron/") {
        if name.is_empty() || name.contains('/') {
            return not_found("unknown route");
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_cron(req, name, auth, state),
            "PATCH" => handle_patch_cron(req, name, auth, state),
            "DELETE" => handle_delete_cron(req, name, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, PATCH, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
        };
    }

    not_found("unknown route")
}

/// Dispatch admin-only `GET /v1/internal/triggers/cron` (called from `dispatch_internal_admin`).
pub(crate) fn dispatch_internal_cron_triggers(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use GET",
        )
        .with_header("Allow", "GET, HEAD");
    }
    let filter = match parse_query_tenant_id(req) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    let items: Vec<JsonValue> = state
        .cron_triggers
        .list(filter)
        .iter()
        .map(record_to_json)
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("triggers".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_cron(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_for_mutation(auth, body_tid, query_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("`name` must be a non-empty string");
    };
    let Some(expr) = get_non_null(&obj, "expr").and_then(JsonValue::as_str) else {
        return bad_request("`expr` must be a 5-field UTC cron string");
    };

    let target_function = match parse_optional_str(&obj, "target_function") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target_image = match parse_optional_str(&obj, "target_image") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let spec_digest = match parse_optional_str(&obj, "spec_digest") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let at_least_once = match parse_optional_bool(&obj, "at_least_once", true) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cancel_existing_run = match parse_optional_bool(&obj, "cancel_existing_run", false) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let enabled = match parse_optional_bool(&obj, "enabled", true) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let spec = CronTriggerSpec {
        name: name.to_owned(),
        expr: expr.to_owned(),
        target_function,
        target_image,
        spec_digest,
        at_least_once,
        cancel_existing_run,
        enabled,
    };

    match state.cron_triggers.create(tenant_id, spec) {
        Ok(rec) => HttpResponse::json(201, "Created", &record_to_json(&rec)),
        Err(CronError::InvalidInput(msg)) => bad_request(&msg),
        Err(err @ CronError::AlreadyExists { .. }) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
        Err(CronError::NotFound { .. }) => not_found("cron trigger not found"),
        Err(err @ CronError::QuotaExceeded { .. }) => {
            HttpResponse::error(true, 403, "Forbidden", "quota_exceeded", &err.to_string())
        }
    }
}

fn handle_list_cron(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let filter = match auth {
        AuthIdentity::Tenant(caller_tid) => {
            if let Some(requested) = query_tid
                && requested != caller_tid
            {
                return forbidden("tenant API keys cannot list another tenant's cron triggers");
            }
            Some(caller_tid)
        }
        AuthIdentity::Admin => query_tid,
        AuthIdentity::Unauthenticated => unreachable!("checked by require_authenticated"),
    };

    let items: Vec<JsonValue> = state
        .cron_triggers
        .list(filter)
        .iter()
        .map(record_to_json)
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("triggers".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_cron(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_for_mutation(auth, None, query_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    match state.cron_triggers.get(tenant_id, name) {
        Some(rec) => HttpResponse::json(200, "OK", &record_to_json(&rec)),
        None => not_found("cron trigger not found"),
    }
}

fn handle_patch_cron(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_for_mutation(auth, body_tid, query_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let expr = match get_non_null(&obj, "expr") {
        None => None,
        Some(v) => match v.as_str() {
            Some(s) => Some(s.to_owned()),
            None => return bad_request("`expr` must be a string"),
        },
    };
    let target_function = match parse_patch_optional_str(&obj, "target_function") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target_image = match parse_patch_optional_str(&obj, "target_image") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let spec_digest = match parse_patch_optional_str(&obj, "spec_digest") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let at_least_once = match parse_patch_bool(&obj, "at_least_once") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let cancel_existing_run = match parse_patch_bool(&obj, "cancel_existing_run") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let enabled = match parse_patch_bool(&obj, "enabled") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let patch = CronTriggerPatch {
        expr,
        target_function,
        target_image,
        spec_digest,
        at_least_once,
        cancel_existing_run,
        enabled,
    };

    match state.cron_triggers.update(tenant_id, name, patch) {
        Ok(rec) => HttpResponse::json(200, "OK", &record_to_json(&rec)),
        Err(CronError::InvalidInput(msg)) => bad_request(&msg),
        Err(CronError::NotFound { .. }) => not_found("cron trigger not found"),
        Err(err @ CronError::AlreadyExists { .. }) => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
        Err(err @ CronError::QuotaExceeded { .. }) => {
            HttpResponse::error(true, 403, "Forbidden", "quota_exceeded", &err.to_string())
        }
    }
}

fn handle_delete_cron(
    req: &HttpRequest,
    name: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let query_tid = match parse_query_tenant_id(req) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_for_mutation(auth, None, query_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    if !state.cron_triggers.delete(tenant_id, name) {
        return not_found("cron trigger not found");
    }
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("name".into(), JsonValue::from(name));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn resolve_tenant_for_mutation(
    auth: AuthIdentity,
    body_tid: Option<TenantId>,
    query_tid: Option<TenantId>,
) -> Result<TenantId, HttpResponse> {
    if let (Some(b), Some(q)) = (body_tid, query_tid)
        && b != q
    {
        return Err(bad_request(
            "conflicting `tenant_id` in query parameter and request body",
        ));
    }
    let requested = body_tid.or(query_tid);
    match auth {
        AuthIdentity::Tenant(caller_tid) => {
            if let Some(req_tid) = requested
                && req_tid != caller_tid
            {
                return Err(forbidden(
                    "tenant API keys cannot operate on another tenant's cron triggers",
                ));
            }
            Ok(caller_tid)
        }
        AuthIdentity::Admin => Ok(requested.unwrap_or(DEFAULT_TENANT_ID)),
        AuthIdentity::Unauthenticated => unreachable!("checked by require_authenticated"),
    }
}

fn parse_query_tenant_id(req: &HttpRequest) -> Result<Option<TenantId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    let tid = raw
        .trim()
        .parse::<TenantId>()
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))?;
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn parse_body_tenant_id(obj: &JsonObject) -> Result<Option<TenantId>, HttpResponse> {
    let Some(v) = get_non_null(obj, "tenant_id") else {
        return Ok(None);
    };
    let tid = v
        .as_u64()
        .ok_or_else(|| bad_request("`tenant_id` must be an unsigned integer"))?;
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn parse_optional_str(obj: &JsonObject, key: &str) -> Result<Option<String>, HttpResponse> {
    match get_non_null(obj, key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| bad_request(&format!("`{key}` must be a string"))),
    }
}

fn parse_patch_optional_str(
    obj: &JsonObject,
    key: &str,
) -> Result<Option<Option<String>>, HttpResponse> {
    match obj.get(key) {
        None => Ok(None),
        Some(JsonValue::Null) => Ok(Some(None)),
        Some(v) => v
            .as_str()
            .map(|s| Some(Some(s.to_owned())))
            .ok_or_else(|| bad_request(&format!("`{key}` must be a string or null"))),
    }
}

fn parse_optional_bool(obj: &JsonObject, key: &str, default: bool) -> Result<bool, HttpResponse> {
    match get_non_null(obj, key) {
        None => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad_request(&format!("`{key}` must be a boolean"))),
    }
}

fn parse_patch_bool(obj: &JsonObject, key: &str) -> Result<Option<bool>, HttpResponse> {
    match get_non_null(obj, key) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| bad_request(&format!("`{key}` must be a boolean"))),
    }
}

fn record_to_json(rec: &CronTriggerRecord) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("schedule_id".into(), JsonValue::from(rec.schedule_id));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert("name".into(), JsonValue::from(rec.name.as_str()));
    obj.insert("expr".into(), JsonValue::from(rec.expr.as_str()));
    obj.insert(
        "target_function".into(),
        match &rec.target_function {
            Some(s) => JsonValue::from(s.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "target_image".into(),
        match &rec.target_image {
            Some(s) => JsonValue::from(s.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "spec_digest".into(),
        match &rec.spec_digest {
            Some(s) => JsonValue::from(s.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert("at_least_once".into(), JsonValue::from(rec.at_least_once));
    obj.insert(
        "cancel_existing_run".into(),
        JsonValue::from(rec.cancel_existing_run),
    );
    obj.insert("enabled".into(), JsonValue::from(rec.enabled));
    obj.insert(
        "next_firing_unix_sec".into(),
        match rec.next_firing_unix_sec {
            Some(ts) => JsonValue::from(ts),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "last_fired_unix_sec".into(),
        match rec.last_fired_unix_sec {
            Some(ts) => JsonValue::from(ts),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    JsonValue::Object(obj)
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn forbidden(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 403, "Forbidden", "forbidden", msg)
}

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}

// ============================================================================
// 5. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn ymdhm(year: i64, month: u8, day: u8, hour: u8, minute: u8) -> u64 {
        utc_to_unix_sec(year, month, day, hour, minute).expect("valid UTC timestamp")
    }

    #[test]
    fn utc_calendar_roundtrip_and_leap_years() {
        let cases = [
            (1970, 1, 1, 0, 0, 4u8),  // Thursday
            (1970, 1, 4, 0, 0, 0u8),  // Sunday
            (2000, 2, 29, 12, 30, 2), // Leap year divisible by 400 (Tuesday)
            (2024, 2, 29, 23, 59, 4), // Leap year (Thursday)
            (2100, 3, 1, 0, 0, 1),    // 2100 is NOT a leap year (Monday)
            (2026, 11, 29, 22, 15, 0),
        ];
        for (y, m, d, h, min, expected_dow) in cases {
            let ts = ymdhm(y, m, d, h, min);
            assert_eq!(unix_sec_to_utc(ts), (y, m, d, h, min, expected_dow));
            assert_eq!(day_of_week_utc(y, m, d), expected_dow);
        }
    }

    #[test]
    fn parse_ranges_steps_lists_and_sunday_7() {
        let e1 = CronExpr::parse("*/15 0-6/2 1,15 1-12/3 7").expect("valid");
        assert!(e1.matches_minute(0));
        assert!(e1.matches_minute(15));
        assert!(e1.matches_minute(30));
        assert!(e1.matches_minute(45));
        assert!(!e1.matches_minute(1));
        assert!(e1.matches_hour(0));
        assert!(e1.matches_hour(2));
        assert!(e1.matches_hour(6));
        assert!(!e1.matches_hour(8));
        assert!(e1.matches_month(1));
        assert!(e1.matches_month(4));
        assert!(e1.matches_month(10));
        assert!(!e1.matches_month(2));

        // DOW 7 and DOW 0 are identical (Sunday).
        let sun0 = CronExpr::parse("0 0 * * 0").expect("sun 0");
        let sun7 = CronExpr::parse("0 0 * * 7").expect("sun 7");
        assert_eq!(sun0, sun7);

        // Range 5-7 covers Fri(5), Sat(6), Sun(0).
        let weekend = CronExpr::parse("0 9 * * 5-7").expect("fri-sun");
        assert!(weekend.matches_day(1, 5));
        assert!(weekend.matches_day(1, 6));
        assert!(weekend.matches_day(1, 0));
        assert!(!weekend.matches_day(1, 1));
    }

    #[test]
    fn parse_rejects_invalid_syntax() {
        let bad = [
            "",
            "   ",
            "* * * *",
            "* * * * * *",
            "*/0 * * * *",
            "0 0 * * 1-5/0",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "10-5 * * * *",
            "5/2 * * * *",
            "1,,2 * * * *",
            ",1 * * * *",
            "1, * * * *",
            "abc * * * *",
            "0\t0 * * *",
            "0 0 * * *\n",
            "0 0 * * \x00",
        ];
        for expr in bad {
            assert!(
                CronExpr::parse(expr).is_err(),
                "expected `{expr:?}` to be rejected"
            );
        }
    }

    #[test]
    fn next_firing_leap_year_feb_29() {
        let expr = CronExpr::parse("0 0 29 2 *").expect("feb 29");
        // From 2024-02-28 23:59 -> 2024-02-29 00:00
        let t1 = expr
            .next_firing_after(ymdhm(2024, 2, 28, 23, 59))
            .expect("2024");
        assert_eq!(t1, ymdhm(2024, 2, 29, 0, 0));

        // Strictly after 2024-02-29 00:00 -> 2028-02-29 00:00
        let t2 = expr.next_firing_after(t1).expect("2028");
        assert_eq!(t2, ymdhm(2028, 2, 29, 0, 0));

        // Across century non-leap year 2100: 2096-02-29 -> 2104-02-29
        let t3 = expr
            .next_firing_after(ymdhm(2096, 2, 29, 0, 0))
            .expect("2104");
        assert_eq!(t3, ymdhm(2104, 2, 29, 0, 0));

        // Impossible date (Feb 31) returns None without hanging.
        let impossible = CronExpr::parse("0 0 31 2 *").expect("syntactically valid");
        assert_eq!(impossible.next_firing_after(ymdhm(2024, 1, 1, 0, 0)), None);
    }

    #[test]
    fn vixie_dom_and_dow_union_semantics() {
        // 15th of the month OR Monday (dow=1), at 00:00 UTC.
        // In Jan 2024: Jan 1 is Monday, Jan 8 is Monday, Jan 15 is Monday, Jan 22 is Monday.
        // In Feb 2024: Feb 15 is Thursday (dow=4), Feb 12 is Monday, Feb 19 is Monday.
        let expr = CronExpr::parse("0 0 15 * 1").expect("dom+dow");
        let after_feb10 = expr.next_firing_after(ymdhm(2024, 2, 10, 0, 0)).unwrap();
        assert_eq!(after_feb10, ymdhm(2024, 2, 12, 0, 0)); // Monday
        let after_feb12 = expr.next_firing_after(after_feb10).unwrap();
        assert_eq!(after_feb12, ymdhm(2024, 2, 15, 0, 0)); // 15th (Thursday)
        let after_feb15 = expr.next_firing_after(after_feb12).unwrap();
        assert_eq!(after_feb15, ymdhm(2024, 2, 19, 0, 0)); // Monday
    }

    #[test]
    fn due_firings_all_four_flag_combinations_and_catchup_cap() {
        let store = CronTriggerStore::new();
        let base_sec = ymdhm(2025, 1, 1, 0, 0);
        let base_ms = base_sec * 1000;

        let combos = [
            ("alo-t-cer-f", true, false),
            ("alo-t-cer-t", true, true),
            ("alo-f-cer-f", false, false),
            ("alo-f-cer-t", false, true),
        ];

        for (name, at_least_once, cancel_existing_run) in combos {
            let rec = store
                .create_at(
                    10,
                    CronTriggerSpec {
                        name: name.to_owned(),
                        expr: "*/5 * * * *".to_owned(),
                        target_function: Some("worker-fn".to_owned()),
                        target_image: None,
                        spec_digest: None,
                        at_least_once,
                        cancel_existing_run,
                        enabled: true,
                    },
                    base_ms,
                )
                .expect("create");
            assert_eq!(rec.at_least_once, at_least_once);
            assert_eq!(rec.cancel_existing_run, cancel_existing_run);
        }

        // Advance 20 minutes: slots at +5, +10, +15, +20 (4 slots).
        let now_sec = base_sec + 20 * 60;
        let planned = store.plan_due_firings(now_sec);

        let by_name = |n: &str| -> Vec<&PlannedCronFiring> {
            planned.iter().filter(|p| p.name == n).collect()
        };

        // at_least_once = true -> all 4 slots.
        for (name, cancel) in [("alo-t-cer-f", false), ("alo-t-cer-t", true)] {
            let items = by_name(name);
            assert_eq!(items.len(), 4, "{name}");
            let expected_ts = [
                base_sec + 5 * 60,
                base_sec + 10 * 60,
                base_sec + 15 * 60,
                base_sec + 20 * 60,
            ];
            for (item, &ts) in items.iter().zip(&expected_ts) {
                assert_eq!(item.scheduled_unix_sec, ts);
                assert_eq!(item.cancel_existing_run, cancel);
                assert_eq!(
                    item.firing_request_id,
                    deterministic_cron_firing_id(item.schedule_id, ts)
                );
            }
        }

        // at_least_once = false -> only the single most recent slot (+20m).
        for (name, cancel) in [("alo-f-cer-f", false), ("alo-f-cer-t", true)] {
            let items = by_name(name);
            assert_eq!(items.len(), 1, "{name}");
            assert_eq!(items[0].scheduled_unix_sec, base_sec + 20 * 60);
            assert_eq!(items[0].cancel_existing_run, cancel);
            assert_eq!(
                items[0].firing_request_id,
                deterministic_cron_firing_id(items[0].schedule_id, base_sec + 20 * 60)
            );
        }

        // Second call at same timestamp yields nothing (state advanced atomically).
        assert!(store.plan_due_firings(now_sec).is_empty());

        // Catchup cap prevents OOM on a multi-year jump.
        let every_min = CronExpr::parse("* * * * *").unwrap();
        let huge_jump = every_min.due_firings(base_sec, base_sec + 10 * 365 * 86_400, true);
        assert_eq!(huge_jump.len(), MAX_CATCHUP_FIRINGS);
        assert_eq!(huge_jump[0], base_sec + 60);

        // at_least_once = false over a 10-year jump returns only the single latest slot in O(1).
        let latest_only = every_min.due_firings(base_sec, base_sec + 10 * 365 * 86_400 + 37, false);
        assert_eq!(latest_only, vec![base_sec + 10 * 365 * 86_400]);
    }

    fn spec(name: &str, expr: &str, at_least_once: bool) -> CronTriggerSpec {
        CronTriggerSpec {
            name: name.to_owned(),
            expr: expr.to_owned(),
            target_function: Some("fn".to_owned()),
            target_image: None,
            spec_digest: None,
            at_least_once,
            cancel_existing_run: false,
            enabled: true,
        }
    }

    /// Reference matcher: evaluates one minute boundary directly from the fields.
    fn naive_matches(expr: &CronExpr, ts: u64) -> bool {
        let (y, mo, d, h, mi, dow) = unix_sec_to_utc(ts);
        assert_eq!(dow, day_of_week_utc(y, mo, d));
        expr.matches_month(mo)
            && expr.matches_day(d, dow)
            && expr.matches_hour(h)
            && expr.matches_minute(mi)
    }

    #[test]
    fn next_and_prev_agree_with_minute_by_minute_scan() {
        let exprs = [
            "* * * * *",
            "*/7 * * * *",
            "0 0 29 2 *",
            "0 0 29 2 1",
            "30 12 * * 0",
            "59 23 31 12 *",
            "0 0 */2 * 1",
            "0 0 1-31/2 * 1",
            "15 3,9,21 1,15,31 * 5-7",
            "0 0 28-31 2 *",
        ];
        // Windows straddling a leap day, a non-leap century, and a year boundary.
        let windows = [
            (ymdhm(2024, 2, 26, 0, 0), 5 * 24 * 60),
            (ymdhm(2100, 2, 26, 0, 0), 5 * 24 * 60),
            (ymdhm(2025, 12, 29, 0, 0), 5 * 24 * 60),
        ];
        for raw in exprs {
            let expr = CronExpr::parse(raw).expect(raw);
            for &(start, minutes) in &windows {
                let matches: Vec<u64> = (0..minutes)
                    .map(|i| start + i * 60)
                    .filter(|&ts| naive_matches(&expr, ts))
                    .collect();
                // next_firing_after walks exactly the scanned matches.
                let mut cursor = start - 1;
                for &want in &matches {
                    let got = expr.next_firing_after(cursor).expect("next");
                    assert_eq!(got, want, "`{raw}` next after {cursor}");
                    cursor = got;
                }
                // prev_firing_at_or_before walks them back, including mid-minute seconds.
                for &want in matches.iter().rev().take(50) {
                    assert_eq!(expr.prev_firing_at_or_before(want), Some(want), "`{raw}`");
                    assert_eq!(expr.prev_firing_at_or_before(want + 59), Some(want));
                    let before = expr.prev_firing_at_or_before(want - 1);
                    assert!(before.is_none_or(|b| b < want), "`{raw}`");
                }
            }
        }
    }

    #[test]
    fn dom_dow_star_semantics_match_cronie() {
        // `*/2` in DOM counts as `*` (cronie DOM_STAR): odd days AND Monday.
        // January 2024 Mondays: 1, 8, 15, 22, 29 -> odd ones: 1, 15, 29.
        let and = CronExpr::parse("0 0 */2 * 1").unwrap();
        assert_eq!(
            and.next_firing_after(ymdhm(2024, 1, 1, 0, 0)),
            Some(ymdhm(2024, 1, 15, 0, 0))
        );
        // `1-31/2` is restricted: odd days OR Monday.
        let or = CronExpr::parse("0 0 1-31/2 * 1").unwrap();
        assert_eq!(
            or.next_firing_after(ymdhm(2024, 1, 1, 0, 0)),
            Some(ymdhm(2024, 1, 3, 0, 0))
        );
        assert_eq!(
            or.next_firing_after(ymdhm(2024, 1, 7, 0, 0)),
            Some(ymdhm(2024, 1, 8, 0, 0))
        );
        // DOW-only and DOM-only.
        let mondays = CronExpr::parse("0 0 * * 1").unwrap();
        assert_eq!(
            mondays.next_firing_after(ymdhm(2024, 1, 2, 0, 0)),
            Some(ymdhm(2024, 1, 8, 0, 0))
        );
        let fifteenth = CronExpr::parse("0 0 15 * *").unwrap();
        assert_eq!(
            fifteenth.next_firing_after(ymdhm(2024, 1, 15, 0, 0)),
            Some(ymdhm(2024, 2, 15, 0, 0))
        );
        // Leap day OR any Monday in February.
        let leap_or_monday = CronExpr::parse("0 0 29 2 1").unwrap();
        assert_eq!(
            leap_or_monday.next_firing_after(ymdhm(2024, 2, 26, 0, 0)),
            Some(ymdhm(2024, 2, 29, 0, 0))
        );
        assert_eq!(
            leap_or_monday.next_firing_after(ymdhm(2025, 2, 24, 0, 0)),
            Some(ymdhm(2026, 2, 2, 0, 0))
        );
    }

    #[test]
    fn year_rollover_both_directions() {
        let expr = CronExpr::parse("59 23 31 12 *").unwrap();
        assert_eq!(
            expr.next_firing_after(ymdhm(2025, 6, 1, 0, 0)),
            Some(ymdhm(2025, 12, 31, 23, 59))
        );
        assert_eq!(
            expr.next_firing_after(ymdhm(2025, 12, 31, 23, 59)),
            Some(ymdhm(2026, 12, 31, 23, 59))
        );
        assert_eq!(
            expr.prev_firing_at_or_before(ymdhm(2026, 1, 1, 0, 0)),
            Some(ymdhm(2025, 12, 31, 23, 59))
        );
        let jan1 = CronExpr::parse("0 0 1 1 *").unwrap();
        assert_eq!(
            jan1.prev_firing_at_or_before(ymdhm(2025, 12, 31, 23, 59)),
            Some(ymdhm(2025, 1, 1, 0, 0))
        );
        // Nothing before the epoch.
        assert_eq!(jan1.prev_firing_at_or_before(0), Some(0));
        let feb = CronExpr::parse("0 0 1 2 *").unwrap();
        assert_eq!(feb.prev_firing_at_or_before(ymdhm(1970, 1, 15, 0, 0)), None);
        // No overflow near u64::MAX.
        assert_eq!(
            CronExpr::parse("* * * * *")
                .unwrap()
                .next_firing_after(u64::MAX),
            None
        );
    }

    #[test]
    fn store_rejects_limits_and_never_firing_expressions() {
        let store = CronTriggerStore::new();
        let now_ms = ymdhm(2025, 1, 1, 0, 0) * 1000;

        for never in ["0 0 31 2 *", "0 0 30 2 *", "0 0 31 4,6,9,11 *"] {
            let err = store
                .create_at(1, spec("never", never, true), now_ms)
                .unwrap_err();
            assert!(
                matches!(err, CronError::InvalidInput(_)),
                "{never}: {err:?}"
            );
        }
        // Feb 29 is rare but real.
        store
            .create_at(1, spec("leap", "0 0 29 2 *", true), now_ms)
            .expect("feb 29 fires");
        // PATCH to a never-firing expression is refused and leaves the record intact.
        let err = store
            .update_at(
                1,
                "leap",
                CronTriggerPatch {
                    expr: Some("0 0 31 2 *".to_owned()),
                    ..CronTriggerPatch::default()
                },
                now_ms,
            )
            .unwrap_err();
        assert!(matches!(err, CronError::InvalidInput(_)));
        assert_eq!(store.get(1, "leap").unwrap().expr, "0 0 29 2 *");

        let long_expr = format!("0 0 * * *{}", " ".repeat(MAX_CRON_EXPR_LEN));
        assert!(CronExpr::parse(&long_expr).is_err());
        assert!(matches!(
            store.create_at(1, spec("padded", &long_expr, true), now_ms),
            Err(CronError::InvalidInput(_))
        ));
        let mut long_target = spec("long-target", "* * * * *", true);
        long_target.target_function = Some("f".repeat(MAX_CRON_TARGET_LEN + 1));
        assert!(matches!(
            store.create_at(1, long_target, now_ms),
            Err(CronError::InvalidInput(_))
        ));
        let mut long_name = spec("x", "* * * * *", true);
        long_name.name = "a".repeat(MAX_TRIGGER_NAME_LEN + 1);
        assert!(store.create_at(1, long_name, now_ms).is_err());
        assert!(
            store
                .create_at(0, spec("zero", "* * * * *", true), now_ms)
                .is_err()
        );

        // Per-tenant quota: tenant 2 fills up, tenant 3 is unaffected.
        for i in 0..MAX_CRON_TRIGGERS_PER_TENANT {
            store
                .create_at(2, spec(&format!("t{i}"), "0 * * * *", true), now_ms)
                .expect("under quota");
        }
        assert_eq!(
            store.create_at(2, spec("one-more", "0 * * * *", true), now_ms),
            Err(CronError::QuotaExceeded {
                tenant_id: 2,
                limit: MAX_CRON_TRIGGERS_PER_TENANT
            })
        );
        store
            .create_at(3, spec("one-more", "0 * * * *", true), now_ms)
            .expect("other tenant unaffected");
        assert!(store.delete(2, "t0"));
        store
            .create_at(2, spec("one-more", "0 * * * *", true), now_ms)
            .expect("room after delete");
    }

    #[test]
    fn updates_never_replan_a_slot_already_planned() {
        let store = CronTriggerStore::new();
        let base = ymdhm(2025, 1, 1, 0, 0);
        store
            .create_at(7, spec("every-min", "* * * * *", true), base * 1000)
            .unwrap();

        // The planner's clock runs ahead of the API's: it plans 10 slots.
        let ahead = base + 10 * 60;
        assert_eq!(store.plan_due_firings(ahead).len(), 10);

        // An API-side PATCH stamped with an older clock changes the expression
        // and toggles enabled; none of that may rewind the cursor.
        for patch in [
            CronTriggerPatch {
                expr: Some("*/1 * * * *".to_owned()),
                ..CronTriggerPatch::default()
            },
            CronTriggerPatch {
                enabled: Some(false),
                ..CronTriggerPatch::default()
            },
            CronTriggerPatch {
                enabled: Some(true),
                ..CronTriggerPatch::default()
            },
        ] {
            let rec = store
                .update_at(7, "every-min", patch, (base + 60) * 1000)
                .unwrap();
            if rec.enabled {
                assert_eq!(rec.next_firing_unix_sec, Some(ahead + 60));
            }
        }
        assert!(store.plan_due_firings(ahead).is_empty());
        let next = store.plan_due_firings(ahead + 60);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].scheduled_unix_sec, ahead + 60);
    }

    #[test]
    fn disabled_triggers_skip_missed_slots_on_reenable() {
        let store = CronTriggerStore::new();
        let base = ymdhm(2025, 1, 1, 0, 0);
        store
            .create_at(7, spec("five", "*/5 * * * *", true), base * 1000)
            .unwrap();
        let off = CronTriggerPatch {
            enabled: Some(false),
            ..CronTriggerPatch::default()
        };
        store.update_at(7, "five", off, base * 1000).unwrap();
        assert!(store.plan_due_firings(base + 3600).is_empty());

        let on = CronTriggerPatch {
            enabled: Some(true),
            ..CronTriggerPatch::default()
        };
        let rec = store
            .update_at(7, "five", on, (base + 3600) * 1000)
            .unwrap();
        assert_eq!(rec.next_firing_unix_sec, Some(base + 3600 + 300));
        let planned = store.plan_due_firings(base + 3600 + 600);
        let slots: Vec<u64> = planned.iter().map(|p| p.scheduled_unix_sec).collect();
        assert_eq!(slots, vec![base + 3600 + 300, base + 3600 + 600]);
        assert_eq!(
            store.get(7, "five").unwrap().last_fired_unix_sec,
            Some(base + 3600 + 600)
        );
    }

    #[test]
    fn catchup_cap_resumes_without_gaps_or_duplicates() {
        let store = CronTriggerStore::new();
        let base = ymdhm(2025, 1, 1, 0, 0);
        store
            .create_at(7, spec("every-min", "* * * * *", true), base * 1000)
            .unwrap();
        let total = MAX_CATCHUP_FIRINGS as u64 * 2 + 17;
        let now = base + total * 60;
        let mut all = Vec::new();
        loop {
            let batch = store.plan_due_firings(now);
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= MAX_CATCHUP_FIRINGS);
            all.extend(batch.into_iter().map(|p| p.scheduled_unix_sec));
        }
        let want: Vec<u64> = (1..=total).map(|i| base + i * 60).collect();
        assert_eq!(all, want);
    }

    #[test]
    fn concurrent_planners_never_double_fire() {
        let store = CronTriggerStore::new();
        let base = ymdhm(2025, 1, 1, 0, 0);
        for (tid, name) in [(1, "a"), (1, "b"), (2, "a")] {
            store
                .create_at(tid, spec(name, "* * * * *", true), base * 1000)
                .unwrap();
        }
        let minutes = 240u64;
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let mut out = Vec::new();
                    for i in 0..=minutes {
                        // Interleaved, partly out-of-order clocks.
                        let m = if (i + t) % 3 == 0 {
                            i.saturating_sub(2)
                        } else {
                            i
                        };
                        out.extend(store.plan_due_firings(base + m * 60 + t));
                    }
                    out
                })
            })
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for h in handles {
            for p in h.join().unwrap() {
                assert_eq!(
                    p.firing_request_id,
                    deterministic_cron_firing_id(p.schedule_id, p.scheduled_unix_sec)
                );
                assert!(
                    seen.insert((p.schedule_id, p.scheduled_unix_sec)),
                    "double fire of {p:?}"
                );
            }
        }
        // Drain whatever the last-clock thread did not reach, then check completeness.
        for p in store.plan_due_firings(base + minutes * 60 + 59) {
            assert!(seen.insert((p.schedule_id, p.scheduled_unix_sec)));
        }
        assert_eq!(seen.len(), 3 * minutes as usize);
    }
}
