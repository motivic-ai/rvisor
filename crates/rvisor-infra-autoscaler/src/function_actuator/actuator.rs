//! Core Discover -> Sample -> Decide -> Act -> Retire function pool actuation loop.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use rvisor_protocol::ProjectId;

use super::api_client::{
    DEFAULT_FUNCTION_REFRESH_INTERVAL, FunctionApiClient, FunctionApiError, RevisionReplicaStatus,
    ScaleFunctionRequest, ScaleQueueSample,
};
use crate::function_discovery::{DiscoveredFunction, FunctionDiscoveryClient};
use crate::json::json_quote;
use crate::pool_scaler::{
    FunctionQueueSource, PoolAutoscaler, PoolDecision, PoolLoad, PoolSignals,
};
use crate::signals::FleetSignals;

/// Last API outcome observed for one function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PoolApiStatus {
    Ok(u16),
    Refused(u16),
    Failed(u16),
    TransportError,
}

impl PoolApiStatus {
    fn from_error(err: &FunctionApiError) -> Self {
        match err {
            FunctionApiError::HttpStatus { status, .. } if err.is_refusal() => {
                Self::Refused(*status)
            }
            FunctionApiError::HttpStatus { status, .. } => Self::Failed(*status),
            FunctionApiError::Transport(_) => Self::TransportError,
        }
    }

    /// Canonical compact status string emitted in daemon `/status` JSON.
    pub fn to_status_string(&self) -> String {
        match self {
            Self::Ok(code) | Self::Refused(code) | Self::Failed(code) => code.to_string(),
            Self::TransportError => "transport_error".to_owned(),
        }
    }
}

/// Per-pool status summary exposed by the daemon `/status` endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolStatusEntry {
    pub pool_id: String,
    pub last_desired: Option<u32>,
    pub last_api_status: Option<PoolApiStatus>,
}

/// Point-in-time snapshot of function pool actuation metrics for daemon `/status`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionPoolsStatusSnapshot {
    pub pools_known: usize,
    pub last_round_duration_ms: u64,
    pub posts_sent: u64,
    pub posts_failed: u64,
    pub posts_refused: u64,
    pub samples_skipped: u64,
    pub revisions_retired: u64,
    pub pools: Vec<FunctionPoolStatusEntry>,
}

impl FunctionPoolsStatusSnapshot {
    /// Encode this snapshot as compact JSON matching the daemon `/status` format.
    pub fn to_json(&self) -> String {
        let mut pools_json = String::from("[");
        for (idx, entry) in self.pools.iter().enumerate() {
            if idx > 0 {
                pools_json.push(',');
            }
            let desired = match entry.last_desired {
                Some(d) => d.to_string(),
                None => "null".to_owned(),
            };
            let api_status = match &entry.last_api_status {
                Some(st) => json_quote(&st.to_status_string()),
                None => "null".to_owned(),
            };
            pools_json.push_str(&format!(
                "{{\"pool_id\":{},\"last_desired\":{},\"last_api_status\":{}}}",
                json_quote(&entry.pool_id),
                desired,
                api_status
            ));
        }
        pools_json.push(']');

        format!(
            "{{\"pools_known\":{},\"last_round_duration_ms\":{},\"posts_sent\":{},\"posts_failed\":{},\"posts_refused\":{},\"samples_skipped\":{},\"revisions_retired\":{},\"pools\":{}}}",
            self.pools_known,
            self.last_round_duration_ms,
            self.posts_sent,
            self.posts_failed,
            self.posts_refused,
            self.samples_skipped,
            self.revisions_retired,
            pools_json
        )
    }
}

/// Summary of one [`FunctionPoolActuator::run_round`] pass.
#[derive(Clone, Debug, Default)]
pub struct FunctionRoundReport {
    pub discovered: usize,
    pub discovery_failed: bool,
    pub samples_skipped: u64,
    pub posts_sent: u64,
    pub posts_failed: u64,
    pub posts_refused: u64,
    pub revisions_retired: u64,
    pub decisions: BTreeMap<String, PoolDecision>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct PoolActuatorState {
    last_desired: Option<u32>,
    last_acked_desired: Option<u32>,
    last_posted_at: Option<Instant>,
    last_post_failed: bool,
    last_admission_held: bool,
    refused_at: Option<Instant>,
    last_refusal: Option<(u16, String)>,
    last_api_status: Option<PoolApiStatus>,
    retired: bool,
    retire_refused_at: Option<Instant>,
    last_retire_refusal: Option<(u16, String)>,
}

/// Drives periodic discovery, queue sampling, scaling decisions, API scale posts,
/// and non-current revision retirement for Function pools.
#[derive(Clone, Debug)]
pub struct FunctionPoolActuator {
    discovery: FunctionDiscoveryClient,
    autoscaler: PoolAutoscaler,
    pools: BTreeMap<String, PoolActuatorState>,
    shadow: bool,
    refresh_interval: Duration,
    last_round_duration_ms: u64,
    posts_sent: u64,
    posts_failed: u64,
    posts_refused: u64,
    samples_skipped: u64,
    revisions_retired: u64,
    refusal_logs_emitted: u64,
    held_logs_emitted: u64,
    last_discovery_error: Option<String>,
}

impl FunctionPoolActuator {
    /// Create a new actuator using [`DEFAULT_FUNCTION_REFRESH_INTERVAL`].
    pub fn new(shadow: bool) -> Self {
        Self {
            discovery: FunctionDiscoveryClient::new_reconciler(),
            autoscaler: PoolAutoscaler::new(),
            pools: BTreeMap::new(),
            shadow,
            refresh_interval: DEFAULT_FUNCTION_REFRESH_INTERVAL,
            last_round_duration_ms: 0,
            posts_sent: 0,
            posts_failed: 0,
            posts_refused: 0,
            samples_skipped: 0,
            revisions_retired: 0,
            refusal_logs_emitted: 0,
            held_logs_emitted: 0,
            last_discovery_error: None,
        }
    }

    /// Override the refresh/refusal retry interval (defaults to 10 s).
    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval;
        self
    }

    /// Number of distinct refusal log lines emitted across rounds.
    pub fn refusal_logs_emitted(&self) -> u64 {
        self.refusal_logs_emitted
    }

    /// Number of distinct admission-hold log lines emitted across rounds.
    pub fn held_logs_emitted(&self) -> u64 {
        self.held_logs_emitted
    }

    /// Build a point-in-time status snapshot for the daemon `/status` endpoint.
    pub fn status_snapshot(&self) -> FunctionPoolsStatusSnapshot {
        let pools = self
            .pools
            .iter()
            .map(|(pool_id, st)| FunctionPoolStatusEntry {
                pool_id: pool_id.clone(),
                last_desired: st.last_desired,
                last_api_status: st.last_api_status.clone(),
            })
            .collect();
        FunctionPoolsStatusSnapshot {
            pools_known: self.pools.len(),
            last_round_duration_ms: self.last_round_duration_ms,
            posts_sent: self.posts_sent,
            posts_failed: self.posts_failed,
            posts_refused: self.posts_refused,
            samples_skipped: self.samples_skipped,
            revisions_retired: self.revisions_retired,
            pools,
        }
    }

    /// Execute one Discover -> Sample -> Decide -> Act -> Retire round, returning early
    /// before any network call once `should_stop` reports `true`.
    pub fn run_round<A, Q, F>(
        &mut self,
        api: &mut A,
        queue: &mut Q,
        now: Instant,
        now_unix_ms: u64,
        fleet: &mut FleetSignals,
        mut should_stop: F,
    ) -> FunctionRoundReport
    where
        A: FunctionApiClient,
        Q: FunctionQueueSource,
        F: FnMut() -> bool,
    {
        let wall_start = Instant::now();
        let mut report = FunctionRoundReport::default();

        if should_stop() {
            return self.finish_round(wall_start, report, BTreeMap::new());
        }
        match api.list_functions() {
            Ok(functions) => {
                match self
                    .discovery
                    .reconcile_snapshot(functions, &mut self.autoscaler)
                {
                    Ok(sync) => {
                        report.discovered = sync.discovered;
                        self.last_discovery_error = None;
                        let managed = self.discovery.managed_functions();
                        self.pools
                            .retain(|pool_id, _| managed.contains_key(pool_id));
                        for pool_id in managed.keys() {
                            self.pools.entry(pool_id.clone()).or_default();
                        }
                    }
                    Err(err) => {
                        report.discovery_failed = true;
                        self.log_discovery_error(err.to_string());
                    }
                }
            }
            Err(err) => {
                report.discovery_failed = true;
                self.log_discovery_error(err.to_string());
            }
        }

        let managed: Vec<(String, DiscoveredFunction)> = self
            .discovery
            .managed_functions()
            .iter()
            .map(|(id, f)| (id.clone(), f.clone()))
            .collect();

        let mut unique_fns: BTreeSet<(ProjectId, String)> = BTreeSet::new();
        for (_, func) in &managed {
            unique_fns.insert((func.tenant_id, func.name.clone()));
        }

        let mut status_by_fn: BTreeMap<(ProjectId, String), BTreeMap<u64, RevisionReplicaStatus>> =
            BTreeMap::new();
        for (tenant_id, name) in unique_fns {
            if should_stop() {
                return self.finish_round(wall_start, report, BTreeMap::new());
            }
            if let Ok(revs) = api.function_status(tenant_id, &name) {
                status_by_fn.insert((tenant_id, name), revs);
            }
        }

        let mut signals: BTreeMap<String, PoolSignals> = BTreeMap::new();
        let mut sampled_queues: BTreeMap<String, ScaleQueueSample> = BTreeMap::new();
        let mut round_replicas: BTreeMap<String, RevisionReplicaStatus> = BTreeMap::new();

        for (pool_id, func) in &managed {
            if should_stop() {
                return self.finish_round(wall_start, report, BTreeMap::new());
            }
            let Some(replicas) = status_by_fn
                .get(&(func.tenant_id, func.name.clone()))
                .and_then(|revs| revs.get(&func.revision))
                .copied()
            else {
                self.samples_skipped = self.samples_skipped.saturating_add(1);
                report.samples_skipped = report.samples_skipped.saturating_add(1);
                continue;
            };

            let (load, sampled_at) = match queue.poll_queue(func.queue_object_id) {
                Ok(pair) => pair,
                Err(_) => {
                    self.samples_skipped = self.samples_skipped.saturating_add(1);
                    report.samples_skipped = report.samples_skipped.saturating_add(1);
                    continue;
                }
            };

            let PoolLoad::Function {
                queued,
                in_flight,
                oldest_queued_age,
            } = load
            else {
                self.samples_skipped = self.samples_skipped.saturating_add(1);
                report.samples_skipped = report.samples_skipped.saturating_add(1);
                continue;
            };

            round_replicas.insert(pool_id.clone(), replicas);

            let sample = ScaleQueueSample {
                queued,
                in_flight,
                oldest_queued_age_ms: oldest_queued_age
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                sampled_at_unix_ms: now_unix_ms,
            };
            sampled_queues.insert(pool_id.clone(), sample);
            signals.insert(
                pool_id.clone(),
                PoolSignals {
                    load,
                    ready_replicas: replicas.ready,
                    starting_replicas: replicas.starting,
                    draining_replicas: replicas.stopping,
                    sampled_at,
                },
            );
        }

        if should_stop() {
            return self.finish_round(wall_start, report, BTreeMap::new());
        }

        let tick_now = signals
            .values()
            .map(|s| s.sampled_at)
            .fold(now, Instant::max);
        let decisions = self.autoscaler.tick(tick_now, &signals, fleet);
        for (pool_id, decision) in &decisions {
            if let Some(state) = self.pools.get_mut(pool_id) {
                state.last_desired = Some(decision.desired_replicas);
            }
        }

        let mut scale_errored_this_round: BTreeSet<String> = BTreeSet::new();
        if !self.shadow {
            for (pool_id, func) in &managed {
                if should_stop() {
                    return self.finish_round(wall_start, report, decisions);
                }
                let Some(decision) = decisions.get(pool_id) else {
                    continue;
                };
                let Some(&sample) = sampled_queues.get(pool_id) else {
                    continue;
                };
                let Some(state) = self.pools.get_mut(pool_id) else {
                    continue;
                };
                if state.retired {
                    continue;
                }

                let should_post = if let Some(refused_at) = state.refused_at {
                    tick_now.saturating_duration_since(refused_at) >= self.refresh_interval
                } else {
                    let desired_changed =
                        state.last_acked_desired != Some(decision.desired_replicas);
                    let refresh_due = match state.last_posted_at {
                        None => true,
                        Some(prev) => {
                            tick_now.saturating_duration_since(prev) >= self.refresh_interval
                        }
                    };
                    desired_changed || state.last_post_failed || refresh_due
                };

                if !should_post {
                    continue;
                }

                let req = ScaleFunctionRequest {
                    tenant_id: func.tenant_id,
                    name: func.name.clone(),
                    revision: func.revision,
                    desired_replicas: decision.desired_replicas,
                    sample,
                };

                self.posts_sent = self.posts_sent.saturating_add(1);
                report.posts_sent = report.posts_sent.saturating_add(1);

                match api.scale_function(&req) {
                    Ok(resp) => {
                        state.last_acked_desired = Some(resp.desired);
                        state.last_posted_at = Some(tick_now);
                        state.last_post_failed = false;
                        state.refused_at = None;
                        state.last_refusal = None;
                        if resp.admission_held {
                            if !state.last_admission_held {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function scale held by admission for `{pool_id}`: requested={}, applied={}",
                                    req.desired_replicas, resp.desired
                                );
                                state.last_admission_held = true;
                                self.held_logs_emitted = self.held_logs_emitted.saturating_add(1);
                            }
                        } else {
                            state.last_admission_held = false;
                        }
                        round_replicas.insert(pool_id.clone(), resp);
                        state.last_api_status = Some(PoolApiStatus::Ok(200));
                    }
                    Err(err) if err.is_refusal() => {
                        self.posts_refused = self.posts_refused.saturating_add(1);
                        report.posts_refused = report.posts_refused.saturating_add(1);
                        state.last_post_failed = false;
                        state.refused_at = Some(tick_now);
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        if let FunctionApiError::HttpStatus { status, body } = err {
                            let key = (status, body);
                            if state.last_refusal.as_ref() != Some(&key) {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function scale refused for `{pool_id}`: HTTP {} {}",
                                    key.0, key.1
                                );
                                state.last_refusal = Some(key);
                                self.refusal_logs_emitted =
                                    self.refusal_logs_emitted.saturating_add(1);
                            }
                        }
                        scale_errored_this_round.insert(pool_id.clone());
                    }
                    Err(err) => {
                        self.posts_failed = self.posts_failed.saturating_add(1);
                        report.posts_failed = report.posts_failed.saturating_add(1);
                        state.last_post_failed = true;
                        state.refused_at = None;
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        scale_errored_this_round.insert(pool_id.clone());
                    }
                }
            }
        }

        if !self.shadow {
            for (pool_id, func) in &managed {
                if should_stop() {
                    return self.finish_round(wall_start, report, decisions);
                }
                if func.current || scale_errored_this_round.contains(pool_id) {
                    continue;
                }
                let Some(decision) = decisions.get(pool_id) else {
                    continue;
                };
                let Some(&sample) = sampled_queues.get(pool_id) else {
                    continue;
                };
                let Some(state) = self.pools.get_mut(pool_id) else {
                    continue;
                };
                if state.retired {
                    continue;
                }
                if sample.queued != 0 || sample.in_flight != 0 || decision.desired_replicas != 0 {
                    continue;
                }
                if !round_replicas
                    .get(pool_id)
                    .is_some_and(RevisionReplicaStatus::is_empty)
                {
                    continue;
                }
                if let Some(refused_at) = state.retire_refused_at
                    && tick_now.saturating_duration_since(refused_at) < self.refresh_interval
                {
                    continue;
                }

                match api.retire_revision(func.tenant_id, &func.name, func.revision) {
                    Ok(()) => {
                        state.retired = true;
                        state.retire_refused_at = None;
                        state.last_retire_refusal = None;
                        state.last_api_status = Some(PoolApiStatus::Ok(200));
                        self.revisions_retired = self.revisions_retired.saturating_add(1);
                        report.revisions_retired = report.revisions_retired.saturating_add(1);
                    }
                    Err(err) if err.is_refusal() => {
                        state.retire_refused_at = Some(tick_now);
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                        if let FunctionApiError::HttpStatus { status, body } = err {
                            let key = (status, body);
                            if state.last_retire_refusal.as_ref() != Some(&key) {
                                eprintln!(
                                    "rvisor-infra-autoscaler: function revision retire refused for `{pool_id}`: HTTP {} {}",
                                    key.0, key.1
                                );
                                state.last_retire_refusal = Some(key);
                                self.refusal_logs_emitted =
                                    self.refusal_logs_emitted.saturating_add(1);
                            }
                        }
                    }
                    Err(err) => {
                        state.retire_refused_at = None;
                        state.last_api_status = Some(PoolApiStatus::from_error(&err));
                    }
                }
            }
        }

        self.finish_round(wall_start, report, decisions)
    }

    fn finish_round(
        &mut self,
        wall_start: Instant,
        mut report: FunctionRoundReport,
        decisions: BTreeMap<String, PoolDecision>,
    ) -> FunctionRoundReport {
        let duration_ms = u64::try_from(wall_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_round_duration_ms = duration_ms;
        report.decisions = decisions;
        report.duration_ms = duration_ms;
        report
    }

    fn log_discovery_error(&mut self, msg: String) {
        if self.last_discovery_error.as_deref() != Some(msg.as_str()) {
            eprintln!("rvisor-infra-autoscaler: function discovery failed: {msg}");
            self.last_discovery_error = Some(msg);
        }
    }
}
