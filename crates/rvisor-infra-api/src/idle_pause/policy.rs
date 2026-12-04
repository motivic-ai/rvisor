//! Per-sandbox idle auto-pause and transparent auto-resume policy validation.

/// Minimum configurable idle timeout in milliseconds (1 second).
pub const MIN_IDLE_TIMEOUT_MS: u64 = 1_000;

/// Default idle timeout in milliseconds when `auto_pause: true` omits `idle_timeout_ms` (5 minutes).
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;

/// Maximum configurable idle timeout in milliseconds (24 hours).
pub const MAX_IDLE_TIMEOUT_MS: u64 = 86_400_000;

/// Per-sandbox idle auto-pause and tunnel auto-resume policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IdlePausePolicy {
    /// Idle duration in milliseconds before triggering `SnapshotMode::Stop`.
    /// Only meaningful when `auto_pause` is `true` (`0` when `auto_pause` is `false`).
    pub idle_timeout_ms: u64,
    /// Automatically snapshot-stop this sandbox after `idle_timeout_ms` of inactivity.
    pub auto_pause: bool,
    /// Advertise `auto_resume: true` on job-scoped ingress tunnels so edge traffic
    /// transparently wakes the stopped sandbox.
    pub auto_resume: bool,
}

impl IdlePausePolicy {
    /// Construct a policy directly without HTTP range validation (for unit tests).
    pub const fn new_unchecked(idle_timeout_ms: u64, auto_pause: bool, auto_resume: bool) -> Self {
        Self {
            idle_timeout_ms,
            auto_pause,
            auto_resume,
        }
    }

    /// Validate and normalize the optional `POST /v1/sandboxes` fields
    /// `(idle_timeout_ms, auto_pause, auto_resume)`.
    ///
    /// - Returns `Ok(None)` when neither `auto_pause` nor `auto_resume` is enabled.
    /// - Rejects `idle_timeout_ms` when `auto_pause` is not `true`.
    /// - Validates `idle_timeout_ms` is within `MIN_IDLE_TIMEOUT_MS..=MAX_IDLE_TIMEOUT_MS`
    ///   (defaulting to `DEFAULT_IDLE_TIMEOUT_MS` when omitted with `auto_pause: true`).
    /// - Defaults `auto_resume` to `true` when `auto_pause` is `true` and `auto_resume` is omitted.
    pub fn from_create_fields(
        idle_timeout_ms: Option<u64>,
        auto_pause: Option<bool>,
        auto_resume: Option<bool>,
    ) -> Result<Option<Self>, String> {
        let pause_enabled = auto_pause.unwrap_or(false);
        if !pause_enabled {
            if idle_timeout_ms.is_some() {
                return Err("`idle_timeout_ms` requires `auto_pause` to be `true`".to_owned());
            }
            if auto_resume == Some(true) {
                return Ok(Some(Self {
                    idle_timeout_ms: 0,
                    auto_pause: false,
                    auto_resume: true,
                }));
            }
            return Ok(None);
        }

        let timeout_ms = match idle_timeout_ms {
            Some(ms) if (MIN_IDLE_TIMEOUT_MS..=MAX_IDLE_TIMEOUT_MS).contains(&ms) => ms,
            Some(_) => {
                return Err(format!(
                    "`idle_timeout_ms` must be between {MIN_IDLE_TIMEOUT_MS} and {MAX_IDLE_TIMEOUT_MS}"
                ));
            }
            None => DEFAULT_IDLE_TIMEOUT_MS,
        };
        let resume_enabled = auto_resume.unwrap_or(true);
        Ok(Some(Self {
            idle_timeout_ms: timeout_ms,
            auto_pause: true,
            auto_resume: resume_enabled,
        }))
    }
}
