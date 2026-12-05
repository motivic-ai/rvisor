use super::*;

/// The keys that sign job grants and the audience a grant must name for this node.
pub(super) struct GrantCheck {
    verifier: DataGrantVerifier,
    audience: String,
}

/// Presentations and requests refused under a grant since start.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GrantRefusals {
    /// The grant was past its `not_after_unix_ms`.
    pub expired: u64,
    /// The grant was below its job's fence.
    pub fenced: u64,
}

impl DataService {
    /// Start checking job grants: `verifier` holds the signing keys, and a grant must name
    /// `audience`. Returns `false` if the node already has them.
    pub fn require_grants(&self, verifier: DataGrantVerifier, audience: impl Into<String>) -> bool {
        self.grant_check
            .set(GrantCheck {
                verifier,
                audience: audience.into(),
            })
            .is_ok()
    }

    /// Whether a `worker` peer needs a grant on this node.
    pub fn grants_required(&self) -> bool {
        self.grant_check.get().is_some()
    }

    /// Verify the signed grant a connection presented with `GrantPresent`. `presenter` is the
    /// SPIFFE URI of the connection's verified peer.
    pub fn verify_grant(&self, bytes: &[u8], presenter: &str) -> Result<JobGrant, DataError> {
        self.admit_grant_with_raw(self.decode_grant(bytes, presenter)?, Some(bytes))
    }

    pub(crate) fn decode_grant(
        &self,
        bytes: &[u8],
        presenter: &str,
    ) -> Result<DataGrant, DataError> {
        let Some(check) = self.grant_check.get() else {
            return Err(DataError::InvalidArgument(
                "this node was not given grant keys".into(),
            ));
        };
        let grant = check
            .verifier
            .verify(bytes, self.clock.now_unix_ms())
            .map_err(|err| match err {
                DataGrantError::TooLarge | DataGrantError::Malformed(_) => {
                    DataError::InvalidArgument(err.to_string())
                }
                DataGrantError::Expired => {
                    self.grant_refused_expired.fetch_add(1, Ordering::Relaxed);
                    DataError::Unauthorized(err.to_string())
                }
                _ => DataError::Unauthorized(err.to_string()),
            })?;
        if grant.audience != check.audience {
            return Err(DataError::Unauthorized(format!(
                "the grant is for audience '{}', not this node",
                grant.audience
            )));
        }
        if is_reserved_namespace(&grant.namespace) {
            return Err(DataError::Unauthorized(
                "a grant cannot name a reserved namespace".into(),
            ));
        }
        if grant.holder != presenter {
            return Err(DataError::Unauthorized(format!(
                "the grant was issued to '{}', not to '{presenter}'",
                grant.holder
            )));
        }
        Ok(grant)
    }

    /// Holds the grant to its job's fence: below it the grant is refused, above it the fence is
    /// raised (and committed) before the grant is accepted.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn admit_grant(&self, grant: DataGrant) -> Result<JobGrant, DataError> {
        self.admit_grant_with_raw(grant, None)
    }

    pub(crate) fn admit_grant_with_raw(
        &self,
        grant: DataGrant,
        raw_bytes: Option<&[u8]>,
    ) -> Result<JobGrant, DataError> {
        let job_id = grant.job_id;
        let fence = JobFence {
            incarnation: grant.incarnation,
            epoch: grant.epoch.0,
        };
        let mut admitted_term = 0u64;
        if self.log.is_replicated() {
            self.log.check_leader()?;
            admitted_term = self.ensure_leader_synced()?;
            self.log.linearize_barrier()?;
            // A barrier in a later term cannot certify the serving state synced in an earlier one.
            if self.synced_leader_term.load(Ordering::Acquire) != self.log.leader_term().0
                || self.log.leader_term().0 != admitted_term
            {
                return Err(DataError::Timeout(
                    "leader term changed during grant admission".into(),
                ));
            }
        }
        let _gate = self
            .session_lifecycle_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _view = self.serving_fences()?;
        let cell = self.fence_cell(job_id);
        let order = cell.order.write().unwrap_or_else(|e| e.into_inner());
        let (highest, committed, mut raised_at, superseded_oids) = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            (
                sessions.highest_fence(job_id),
                sessions.committed_fence(job_id),
                sessions.fence_raised_at(job_id),
                sessions.superseded_ephemeral_objects(job_id, fence),
            )
        };
        let entries = self.catalog_entries(&superseded_oids);
        match highest {
            Some(highest) if fence < highest => {
                self.grant_refused_fenced.fetch_add(1, Ordering::Relaxed);
                return Err(DataError::FencingTokenStale(format!(
                    "{job_id} {fence} < active {highest}"
                )));
            }
            Some(_) if committed == Some(fence) => {}
            _ => {
                let now_ms = self.clock.now_unix_ms();
                let mut w = BinWriter::with_capacity(40);
                w.write_u8(WAL_CMD_FENCE_RAISE);
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
                w.write_u64(now_ms);
                let mut ctx = RequestCtx::with_admitted_term(admitted_term);
                let index = match self.commit_wal_bytes(&mut ctx, w.as_slice()) {
                    Ok(index) => index,
                    Err(err) => {
                        if err.outcome_unknown() {
                            for entry in &entries {
                                entry.retire_if_live(Retirement::DeleteUnconfirmed);
                            }
                        }
                        if matches!(err, DataError::Timeout(_)) {
                            self.mark_fence_unconfirmed(&cell, job_id, fence);
                        }
                        return Err(err);
                    }
                };
                self.apply_fence_raise(&cell, job_id, fence, index, now_ms);
                raised_at = index;
            }
        }
        #[cfg(test)]
        tests::before_grant_counter_sample();
        let moves = cell.moves();
        drop(order);
        Ok(match raw_bytes {
            Some(bytes) => JobGrant::fenced_with_raw(grant, cell, moves, raised_at, bytes),
            None => JobGrant::fenced(grant, cell, moves, raised_at),
        })
    }

    pub(super) fn fence_cell(&self, job_id: JobId) -> Arc<FenceCell> {
        let mut cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        if !cells.contains_key(&job_id) && cells.len() >= 1024 && cells.len().is_power_of_two() {
            // A handle or lock holder owns another Arc, so it keeps the same ordering lock.
            cells.retain(|_, cell| Arc::strong_count(cell) > 1);
        }
        Arc::clone(cells.entry(job_id).or_default())
    }

    pub(super) fn check_expiry(&self, job: JobId, not_after: u64) -> Result<(), DataError> {
        crate::auth::check_grant_expiry(job, not_after, self.clock.now_unix_ms()).inspect_err(
            |_| {
                self.grant_refused_expired.fetch_add(1, Ordering::Relaxed);
            },
        )
    }

    pub(super) fn mutation_check<'a>(&'a self, caller: Caller<'a>) -> MutationCheck<'a> {
        MutationCheck(match caller {
            Caller::Job(grant) => Some((self, grant)),
            _ => None,
        })
    }

    /// Holds a request that waited to its grant again before it is served: the grant may have
    /// expired, or its placement been superseded, while it waited.
    pub(super) fn recheck_grant(&self, caller: Caller<'_>) -> Result<(), DataError> {
        let Caller::Job(grant) = caller else {
            return Ok(());
        };
        self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms)?;
        self.check_grant_fence(grant)
    }

    pub(super) fn check_grant_fence(&self, grant: &JobGrant) -> Result<(), DataError> {
        let Some(moves) = grant.fence_moves() else {
            return Ok(());
        };
        let _view = self.serving_fences()?;
        self.compare_grant_fence(grant.grant().job_id, grant.fence())?;
        grant.fence_holds_at(moves);
        Ok(())
    }

    pub(super) fn compare_grant_fence(
        &self,
        job_id: JobId,
        fence: JobFence,
    ) -> Result<(), DataError> {
        let highest = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .highest_fence(job_id);
        if let Some(highest) = highest
            && fence < highest
        {
            self.grant_refused_fenced.fetch_add(1, Ordering::Relaxed);
            return Err(DataError::FencingTokenStale(format!(
                "{job_id} {fence} < active {highest}"
            )));
        }
        Ok(())
    }
}
