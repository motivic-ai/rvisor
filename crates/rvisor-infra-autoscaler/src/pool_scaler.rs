//! Replica-pool scaling shared by services and functions.
//!
//! A service and a function are one pool of replicas with two front doors: a service's pool is
//! fed by the edge's per-service router and scales on requests in flight plus requests held for a
//! cold start; a function's pool is fed by a queue and scales on its backlog. [`PoolScaler`]
//! decides desired replicas for one pool as a deterministic function of its signals, the monotonic
//! clock and its config; [`PoolAutoscaler`] runs it over many pools and feeds the replicas it
//! wants started into the shape-class signals the machine scaler reads.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use rvisor_protocol::ShapeClassId;

use crate::error::AutoscalerError;
use crate::signals::FleetSignals;

/// Demand seen at a pool's front door.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PoolLoad {
    /// Fields of the same name in `rvisor_infra_edge::service_router::ServiceAutoscalerSignals`.
    Service {
        in_flight_requests: u64,
        held_requests: u64,
        /// Requests refused for auth before reaching the pool. Never demand; carried for traces.
        rejected_auth: u64,
    },
    /// Fields of the same name in `rvisor_infra_data`'s `QueueStatsResp`.
    Function {
        queued: u64,
        in_flight: u64,
        oldest_queued_age: Option<Duration>,
    },
}

impl PoolLoad {
    /// Units of work a replica's concurrency target is measured against.
    pub fn demand(&self) -> u64 {
        match *self {
            Self::Service {
                in_flight_requests,
                held_requests,
                rejected_auth: _,
            } => in_flight_requests.saturating_add(held_requests),
            Self::Function {
                queued, in_flight, ..
            } => queued.saturating_add(in_flight),
        }
    }
}

/// One sample of a pool's state.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PoolSignals {
    pub load: PoolLoad,
    /// Replicas taking new work (draining ones excluded).
    pub ready_replicas: u32,
    /// Replicas requested and not yet ready.
    pub starting_replicas: u32,
    /// Replicas finishing their work; never counted as capacity.
    pub draining_replicas: u32,
    /// Monotonic time the sample was taken.
    pub sampled_at: Instant,
}

impl PoolSignals {
    pub fn capacity(&self) -> u32 {
        self.ready_replicas.saturating_add(self.starting_replicas)
    }
}

/// Scaling settings of one pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolScalerConfig {
    /// Units of demand one replica is sized for.
    pub target_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    /// Extra replicas kept while the pool has any demand.
    pub buffer_replicas: u32,
    /// Demand must stay above capacity this long before scaling up (from zero is immediate).
    pub scaleup_window: Duration,
    /// Demand must stay below capacity this long before scaling down.
    pub scaledown_window: Duration,
    /// A sample older than this holds the pool where it is.
    pub stale_after: Duration,
    /// Functions only: an oldest queued input older than this adds one replica.
    pub queue_age_target: Option<Duration>,
}

impl Default for PoolScalerConfig {
    fn default() -> Self {
        Self {
            target_concurrency: 1,
            min_replicas: 0,
            max_replicas: 16,
            buffer_replicas: 0,
            scaleup_window: Duration::ZERO,
            scaledown_window: Duration::from_secs(60),
            stale_after: Duration::from_secs(10),
            queue_age_target: None,
        }
    }
}

impl PoolScalerConfig {
    pub fn validate(&self) -> Result<(), AutoscalerError> {
        if self.target_concurrency == 0 {
            return Err(AutoscalerError::InvalidConfig(
                "target_concurrency must be >= 1",
            ));
        }
        if self.min_replicas > self.max_replicas {
            return Err(AutoscalerError::InvalidConfig(
                "min_replicas must be <= max_replicas",
            ));
        }
        if self.stale_after.is_zero() {
            return Err(AutoscalerError::InvalidConfig("stale_after must be > 0"));
        }
        Ok(())
    }

    fn clamp(&self, replicas: u32) -> u32 {
        replicas.clamp(self.min_replicas, self.max_replicas)
    }
}

/// Why a [`PoolDecision`] landed where it did.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PoolReason {
    Steady,
    ScaleFromZero,
    ScaleUp,
    ScaleDown,
    HeldByScaleUpWindow,
    HeldByScaleDownWindow,
    StaleSignals,
}

/// Desired replicas for one pool at one instant.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PoolDecision {
    /// Ready plus starting replicas when decided.
    pub current_replicas: u32,
    /// What this sample alone asks for, after min/max.
    pub demand_replicas: u32,
    pub desired_replicas: u32,
    pub reason: PoolReason,
}

impl PoolDecision {
    pub fn replicas_to_start(&self) -> u32 {
        self.desired_replicas.saturating_sub(self.current_replicas)
    }

    pub fn replicas_to_stop(&self) -> u32 {
        self.current_replicas.saturating_sub(self.desired_replicas)
    }
}

/// Desired-replica state machine for one pool.
#[derive(Clone, Debug)]
pub struct PoolScaler {
    config: PoolScalerConfig,
    samples: VecDeque<(Instant, u32)>,
    observed_since: Option<Instant>,
}

impl PoolScaler {
    pub fn new(config: PoolScalerConfig) -> Result<Self, AutoscalerError> {
        config.validate()?;
        Ok(Self {
            config,
            samples: VecDeque::new(),
            observed_since: None,
        })
    }

    pub fn config(&self) -> &PoolScalerConfig {
        &self.config
    }

    /// Replace the config, keeping the observed history.
    pub fn set_config(&mut self, config: PoolScalerConfig) -> Result<(), AutoscalerError> {
        config.validate()?;
        self.config = config;
        Ok(())
    }

    pub fn step(&mut self, signals: &PoolSignals, now: Instant) -> PoolDecision {
        let current = signals.capacity();
        if now.saturating_duration_since(signals.sampled_at) > self.config.stale_after {
            self.samples.clear();
            self.observed_since = None;
            let held = self.config.clamp(current);
            return PoolDecision {
                current_replicas: current,
                demand_replicas: held,
                desired_replicas: held,
                reason: PoolReason::StaleSignals,
            };
        }

        let demand = self.demand_replicas(signals);
        let observed_since = *self.observed_since.get_or_insert(now);
        let horizon = self.config.scaleup_window.max(self.config.scaledown_window);
        self.samples.push_back((now, demand));
        while self
            .samples
            .front()
            .is_some_and(|&(at, _)| now.saturating_duration_since(at) > horizon)
        {
            self.samples.pop_front();
        }

        let (desired, reason) = if current == 0 && demand > 0 {
            (demand, PoolReason::ScaleFromZero)
        } else if demand > current {
            let up = self
                .window(now, self.config.scaleup_window)
                .min()
                .unwrap_or(demand);
            if up > current {
                (up, PoolReason::ScaleUp)
            } else {
                (current, PoolReason::HeldByScaleUpWindow)
            }
        } else if demand < current {
            let down = self
                .window(now, self.config.scaledown_window)
                .max()
                .unwrap_or(demand);
            let observed = now.saturating_duration_since(observed_since);
            if down < current && observed >= self.config.scaledown_window {
                (down, PoolReason::ScaleDown)
            } else {
                (current, PoolReason::HeldByScaleDownWindow)
            }
        } else {
            (current, PoolReason::Steady)
        };

        PoolDecision {
            current_replicas: current,
            demand_replicas: demand,
            desired_replicas: self.config.clamp(desired),
            reason,
        }
    }

    fn window(&self, now: Instant, window: Duration) -> impl Iterator<Item = u32> + '_ {
        self.samples
            .iter()
            .filter(move |&&(at, _)| now.saturating_duration_since(at) <= window)
            .map(|&(_, replicas)| replicas)
    }

    fn demand_replicas(&self, signals: &PoolSignals) -> u32 {
        let demand = signals.load.demand();
        let mut replicas = if demand == 0 {
            0
        } else {
            let base = demand.div_ceil(u64::from(self.config.target_concurrency));
            u32::try_from(base)
                .unwrap_or(u32::MAX)
                .saturating_add(self.config.buffer_replicas)
        };
        if let PoolLoad::Function {
            queued,
            oldest_queued_age: Some(age),
            ..
        } = signals.load
            && queued > 0
            && self
                .config
                .queue_age_target
                .is_some_and(|target| age > target)
        {
            replicas = replicas.max(signals.capacity().saturating_add(1));
        }
        self.config.clamp(replicas)
    }
}

/// Where a pool's replicas are placed, for feeding machine demand.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolSpec {
    pub config: PoolScalerConfig,
    pub shape_class: ShapeClassId,
    pub replica_cpu_millis: u32,
    pub replica_memory_mib: u32,
}

/// Runs a [`PoolScaler`] per pool and feeds replica demand into [`FleetSignals`].
#[derive(Clone, Debug, Default)]
pub struct PoolAutoscaler {
    pools: BTreeMap<String, (PoolSpec, PoolScaler)>,
}

impl PoolAutoscaler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a pool, or replace its spec keeping its history.
    pub fn upsert_pool(
        &mut self,
        pool_id: impl Into<String>,
        spec: PoolSpec,
    ) -> Result<(), AutoscalerError> {
        let pool_id = pool_id.into();
        match self.pools.get_mut(&pool_id) {
            Some((existing, scaler)) => {
                scaler.set_config(spec.config.clone())?;
                *existing = spec;
            }
            None => {
                let scaler = PoolScaler::new(spec.config.clone())?;
                self.pools.insert(pool_id, (spec, scaler));
            }
        }
        Ok(())
    }

    pub fn remove_pool(&mut self, pool_id: &str) -> bool {
        self.pools.remove(pool_id).is_some()
    }

    /// Decide every pool that has a sample and add the replicas each wants started to its shape
    /// class's queue in `fleet`. Call before those replicas are submitted, so the scheduler's own
    /// queue does not count them twice. A pool without a sample gets no decision.
    pub fn tick(
        &mut self,
        now: Instant,
        signals: &BTreeMap<String, PoolSignals>,
        fleet: &mut FleetSignals,
    ) -> BTreeMap<String, PoolDecision> {
        let mut decisions = BTreeMap::new();
        for (pool_id, (spec, scaler)) in &mut self.pools {
            let Some(sample) = signals.get(pool_id) else {
                continue;
            };
            let decision = scaler.step(sample, now);
            if let Some(class) = fleet.classes.get_mut(&spec.shape_class) {
                class.add_pending_replicas(
                    decision.replicas_to_start(),
                    spec.replica_cpu_millis,
                    spec.replica_memory_mib,
                );
            }
            decisions.insert(pool_id.clone(), decision);
        }
        decisions
    }
}
