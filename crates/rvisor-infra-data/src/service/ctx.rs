use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::JobId;

use crate::auth::{Caller, ForwardedGrant, JobGrant};
use crate::catalog::JobFence;
use crate::error::DataError;

use super::DataService;

#[derive(Clone, Copy, Debug)]
pub(super) struct JobCallerInfo {
    pub(super) job_id: JobId,
    pub(super) fence: JobFence,
    pub(super) not_after_unix_ms: u64,
}

#[derive(Default, Debug)]
pub(super) struct RequestCtx {
    pub(super) job_caller: Option<JobCallerInfo>,
    /// Verified raw signed grant bytes + holder URI when `caller` is `Caller::Job`, used to
    /// authenticate cross-region forwarded operations without re-encoding.
    pub(super) forwarded_grant: Option<Arc<ForwardedGrant>>,
    /// Replicated term synchronized at mutation admission (zero outside that request).
    pub(super) admitted_term: u64,
    /// This object operation was forwarded to its home region.
    pub(super) forwarded: bool,
    /// The successful answer was read from this member's catalog.
    pub(super) observed: bool,
    /// The request may have had an effect that this member did not log.
    pub(super) unlogged_effect: bool,
    /// Whether the request running on this thread is already backed by the log: it handed an
    /// entry to `DataLog::append`, or confirmed leadership itself.
    pub(super) confirmed: bool,
    /// Whether the request submitted a log entry that succeeded or ended with an unknown outcome.
    pub(super) proposed: bool,
    /// Whether the handler already checked member stop state at its own commit/delivery point.
    pub(super) completion_checked: bool,
    /// When the by-name read on this request was dispatched: its wait for a publisher keeps to
    /// one proposal timeout from here, the read's barrier included.
    pub(super) read_started: Option<Instant>,
}

impl RequestCtx {
    pub(super) fn for_caller(caller: Caller<'_>) -> Self {
        let (job_caller, forwarded_grant) = match caller {
            Caller::Job(grant) => (
                Some(JobCallerInfo {
                    job_id: grant.grant().job_id,
                    fence: grant.fence(),
                    not_after_unix_ms: grant.grant().not_after_unix_ms,
                }),
                grant.forwarded_grant().map(Arc::clone),
            ),
            _ => (None, None),
        };
        Self {
            job_caller,
            forwarded_grant,
            ..Self::default()
        }
    }

    pub(super) fn with_admitted_term(term: u64) -> Self {
        Self {
            admitted_term: term,
            ..Self::default()
        }
    }

    pub(super) fn with_scoped_admitted_term<R>(
        &mut self,
        term: u64,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let prev = std::mem::replace(&mut self.admitted_term, term);
        let result = f(self);
        self.admitted_term = prev;
        result
    }

    pub(super) fn take_admitted_term(&mut self) -> u64 {
        std::mem::take(&mut self.admitted_term)
    }

    pub(super) fn read_started_or_now(&self) -> Instant {
        self.read_started.unwrap_or_else(Instant::now)
    }
}

/// Check at the object mutation, after acquiring the primitive or waking from its wait.
#[derive(Clone, Copy, Default)]
pub(crate) struct MutationCheck<'a>(pub(super) Option<(&'a DataService, &'a JobGrant)>);

impl MutationCheck<'_> {
    #[inline]
    pub(crate) fn locked<G>(&self, mut acquire: impl FnMut() -> G) -> Result<G, DataError> {
        let mut guard = acquire();
        if let Some((service, grant)) = self.0 {
            loop {
                service.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
                if grant.fence_moves().is_none() {
                    break;
                }
                // Recovery takes the fence view before object locks. Drop the object before
                // consulting it, then acquire and validate the object again.
                drop(guard);
                service.check_grant_fence(grant)?;
                guard = acquire();
            }
        }
        Ok(guard)
    }
}
