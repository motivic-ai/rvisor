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

use rvisor_protocol::{ProjectId, RequestId, deterministic_cron_firing_id};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, deleted_response, get_non_null, now_unix_ms, parse_idempotency_key_header,
    parse_json_body_object, resolve_tenant_context,
};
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
    AlreadyExists { tenant_id: ProjectId, name: String },
    /// Trigger does not exist for the requested tenant (`404`).
    NotFound { tenant_id: ProjectId, name: String },
    /// The tenant already holds [`MAX_CRON_TRIGGERS_PER_TENANT`] triggers (`403 quota_exceeded`).
    QuotaExceeded { tenant_id: ProjectId, limit: usize },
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
    pub tenant_id: ProjectId,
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
    pub tenant_id: ProjectId,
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
    triggers: BTreeMap<(ProjectId, String), StoredCronTrigger>,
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
        tenant_id: ProjectId,
        spec: CronTriggerSpec,
    ) -> Result<CronTriggerRecord, CronError> {
        self.create_at(tenant_id, spec, now_unix_ms())
    }

    /// Create a new cron trigger for `tenant_id` at an explicit timestamp (ms).
    pub fn create_at(
        &self,
        tenant_id: ProjectId,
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
    pub fn get(&self, tenant_id: ProjectId, name: &str) -> Option<CronTriggerRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .get(&(tenant_id, name.to_owned()))
            .map(|s| s.record.clone())
    }

    /// Look up one trigger belonging to `tenant_id` by its numeric `schedule_id`.
    pub fn get_by_id(&self, tenant_id: ProjectId, schedule_id: u64) -> Option<CronTriggerRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .values()
            .find(|s| s.record.tenant_id == tenant_id && s.record.schedule_id == schedule_id)
            .map(|s| s.record.clone())
    }

    /// List triggers deterministically sorted by `(tenant_id, name)`.
    /// When `tenant_filter` is `Some(tid)`, returns only triggers owned by `tid`.
    pub fn list(&self, tenant_filter: Option<ProjectId>) -> Vec<CronTriggerRecord> {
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
        tenant_id: ProjectId,
        name: &str,
        patch: CronTriggerPatch,
    ) -> Result<CronTriggerRecord, CronError> {
        self.update_at(tenant_id, name, patch, now_unix_ms())
    }

    /// Atomically update a trigger belonging to `tenant_id` at an explicit timestamp (ms).
    pub fn update_at(
        &self,
        tenant_id: ProjectId,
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
    pub fn delete(&self, tenant_id: ProjectId, name: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard
            .triggers
            .remove(&(tenant_id, name.to_owned()))
            .is_some()
    }

    /// Atomically update a trigger belonging to `tenant_id` by its numeric `schedule_id`.
    pub fn update_by_id(
        &self,
        tenant_id: ProjectId,
        schedule_id: u64,
        patch: CronTriggerPatch,
    ) -> Result<CronTriggerRecord, CronError> {
        let now_ms = now_unix_ms();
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
        let Some(entry) = guard
            .triggers
            .values_mut()
            .find(|e| e.record.tenant_id == tenant_id && e.record.schedule_id == schedule_id)
        else {
            return Err(CronError::NotFound {
                tenant_id,
                name: schedule_id.to_string(),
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

    /// Delete a trigger belonging to `tenant_id` by its numeric `schedule_id`.
    pub fn delete_by_id(&self, tenant_id: ProjectId, schedule_id: u64) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = guard
            .triggers
            .iter()
            .find(|(_, e)| e.record.tenant_id == tenant_id && e.record.schedule_id == schedule_id)
            .map(|(k, _)| k.clone());
        key.is_some_and(|k| guard.triggers.remove(&k).is_some())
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
// 4. HTTP Handlers: `/v1/triggers/cron` and `/internal/v1/triggers/cron`
// ============================================================================

/// Dispatch `/v1/triggers/cron` and `/v1/triggers/cron/<id>`.
pub(crate) fn dispatch_cron_triggers(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = crate::routes::require_authenticated(auth, true) {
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

    if let Some(id_str) = req.path.strip_prefix("/v1/triggers/cron/") {
        if id_str.is_empty() || id_str.contains('/') {
            return not_found("unknown route");
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_cron(req, id_str, auth, state),
            "PATCH" => handle_patch_cron(req, id_str, auth, state),
            "DELETE" => handle_delete_cron(req, id_str, auth, state),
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

/// Dispatch admin-only `GET /internal/v1/triggers/cron` (called from `dispatch_internal_admin`).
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
        .map(|rec| record_to_json(rec, true))
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("triggers".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_create_cron(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    if let Err(resp) = parse_idempotency_key_header(req) {
        return resp;
    }
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("argv") {
        return bad_request("use `command` instead of `argv`");
    }

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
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
        Ok(rec) => HttpResponse::json(201, "Created", &record_to_json(&rec, false)),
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
    let filter = if matches!(auth, AuthIdentity::Admin) && req.query_param("tenant_id").is_none() {
        None
    } else {
        match resolve_tenant_context(auth, req, None) {
            Ok(tid) => Some(tid),
            Err(resp) => return resp,
        }
    };

    let items: Vec<JsonValue> = state
        .cron_triggers
        .list(filter)
        .iter()
        .map(|rec| record_to_json(rec, false))
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("triggers".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_get_cron(
    req: &HttpRequest,
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let schedule_id =
        match rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, id_str) {
            Ok(id) => id,
            Err(err) => return bad_request(&format!("invalid cron trigger id: {err}")),
        };

    match state.cron_triggers.get_by_id(tenant_id, schedule_id) {
        Some(rec) => HttpResponse::json(200, "OK", &record_to_json(&rec, false)),
        None => not_found("cron trigger not found"),
    }
}

fn handle_patch_cron(
    req: &HttpRequest,
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("argv") {
        return bad_request("use `command` instead of `argv`");
    }

    let body_tid = match parse_body_tenant_id(&obj) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tenant_id = match resolve_tenant_context(auth, req, body_tid) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let schedule_id =
        match rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, id_str) {
            Ok(id) => id,
            Err(err) => return bad_request(&format!("invalid cron trigger id: {err}")),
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

    match state
        .cron_triggers
        .update_by_id(tenant_id, schedule_id, patch)
    {
        Ok(rec) => HttpResponse::json(200, "OK", &record_to_json(&rec, false)),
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
    id_str: &str,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let tenant_id = match resolve_tenant_context(auth, req, None) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let schedule_id =
        match rvisor_common::id::parse_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, id_str) {
            Ok(id) => id,
            Err(err) => return bad_request(&format!("invalid cron trigger id: {err}")),
        };

    if !state.cron_triggers.delete_by_id(tenant_id, schedule_id) {
        return not_found("cron trigger not found");
    }
    deleted_response(id_str)
}

fn parse_query_tenant_id(req: &HttpRequest) -> Result<Option<ProjectId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    let tid = raw
        .trim()
        .parse::<ProjectId>()
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))?;
    if tid == 0 {
        return Err(bad_request("`tenant_id` must be non-zero"));
    }
    Ok(Some(tid))
}

fn parse_body_tenant_id(obj: &JsonObject) -> Result<Option<ProjectId>, HttpResponse> {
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

fn record_to_json(rec: &CronTriggerRecord, internal: bool) -> JsonValue {
    let mut obj = JsonObject::new();
    let cron_id =
        rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, rec.schedule_id);
    obj.insert("id".into(), JsonValue::from(cron_id.as_str()));
    obj.insert("schedule_id".into(), JsonValue::from(cron_id));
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
    if internal {
        obj.insert(
            "spec_digest".into(),
            match &rec.spec_digest {
                Some(s) => JsonValue::from(s.as_str()),
                None => JsonValue::Null,
            },
        );
    }
    obj.insert("at_least_once".into(), JsonValue::from(rec.at_least_once));
    obj.insert(
        "cancel_existing_run".into(),
        JsonValue::from(rec.cancel_existing_run),
    );
    obj.insert("enabled".into(), JsonValue::from(rec.enabled));
    obj.insert(
        "next_firing_unix_ms".into(),
        match rec.next_firing_unix_sec {
            Some(ts) => JsonValue::from(ts.saturating_mul(1000)),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "last_fired_unix_ms".into(),
        match rec.last_fired_unix_sec {
            Some(ts) => JsonValue::from(ts.saturating_mul(1000)),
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

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}

// ============================================================================
// 5. Unit Tests
// ============================================================================

#[cfg(test)]
#[path = "cron_test.rs"]
mod tests;
