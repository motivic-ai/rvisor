//! Live observability counters and JSON status snapshots for the autoscaler daemon.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rvisor_infra_membership::RegionState;

use super::cli::AutoscalerCliConfig;
use crate::function_actuator::FunctionPoolsStatusSnapshot;
use crate::json::json_quote;

/// Point-in-time snapshot of regional blackout guard state exposed in `GET /status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionBlackoutStatusSnapshot {
    pub local_region_state: String,
    pub blackout_active: bool,
    pub paused_regions: usize,
    pub blackouts_entered: u64,
    pub recoveries_completed: u64,
    pub blocked_launches: u64,
}

impl Default for RegionBlackoutStatusSnapshot {
    fn default() -> Self {
        Self {
            local_region_state: region_state_str(RegionState::Healthy).to_owned(),
            blackout_active: false,
            paused_regions: 0,
            blackouts_entered: 0,
            recoveries_completed: 0,
            blocked_launches: 0,
        }
    }
}

impl RegionBlackoutStatusSnapshot {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"local_region_state\":{},\"blackout_active\":{},\"paused_regions\":{},\"blackouts_entered\":{},\"recoveries_completed\":{},\"blocked_launches\":{}}}",
            json_quote(&self.local_region_state),
            self.blackout_active,
            self.paused_regions,
            self.blackouts_entered,
            self.recoveries_completed,
            self.blocked_launches,
        )
    }
}

pub(crate) const fn region_state_str(state: RegionState) -> &'static str {
    match state {
        RegionState::Healthy => "healthy",
        RegionState::Degraded => "degraded",
        RegionState::Blackout => "blackout",
        RegionState::Recovering => "recovering",
    }
}

/// Point-in-time snapshot of rollout controller state exposed in `GET /status`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RolloutStatusSnapshot {
    pub active: bool,
    pub status: String,
    pub current_phase_index: usize,
    pub upgraded_workers: usize,
    pub in_flight_workers: usize,
    pub real_failures: u32,
    pub spot_churn_events_ignored: u64,
}

impl RolloutStatusSnapshot {
    pub fn idle() -> Self {
        Self {
            active: false,
            status: "idle".to_owned(),
            ..Self::default()
        }
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"active\":{},\"status\":{},\"current_phase_index\":{},\"upgraded_workers\":{},\"in_flight_workers\":{},\"real_failures\":{},\"spot_churn_events_ignored\":{}}}",
            self.active,
            json_quote(&self.status),
            self.current_phase_index,
            self.upgraded_workers,
            self.in_flight_workers,
            self.real_failures,
            self.spot_churn_events_ignored,
        )
    }
}

/// Point-in-time snapshot of live autoscaler daemon counters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonStatusSnapshot {
    pub driver: String,
    pub region: String,
    pub shadow: bool,
    pub ticks: u64,
    pub reconcile_runs: u64,
    pub spot_notices_ingested: u64,
    pub last_tick_unix_ms: u64,
    pub shadow_divergences: u64,
    pub tracked_workers: usize,
    pub active_drains: usize,
    pub region_blackout: RegionBlackoutStatusSnapshot,
    pub rollout: RolloutStatusSnapshot,
    pub function_pools: Option<FunctionPoolsStatusSnapshot>,
}

impl DaemonStatusSnapshot {
    /// Encode `GET /healthz` JSON response body.
    pub fn to_healthz_json(&self) -> String {
        format!(
            "{{\"status\":\"ok\",\"driver\":{},\"region\":{},\"shadow\":{},\"ticks\":{}}}",
            json_quote(&self.driver),
            json_quote(&self.region),
            self.shadow,
            self.ticks
        )
    }

    /// Encode `GET /status` JSON response body.
    pub fn to_status_json(&self) -> String {
        let fn_field = match &self.function_pools {
            Some(fp) => format!(",\"function_pools\":{}", fp.to_json()),
            None => String::new(),
        };
        format!(
            "{{\"driver\":{},\"region\":{},\"shadow\":{},\"ticks\":{},\"reconcile_runs\":{},\"spot_notices_ingested\":{},\"last_tick_unix_ms\":{},\"shadow_divergences\":{},\"tracked_workers\":{},\"active_drains\":{},\"region_blackout\":{},\"rollout\":{}{}}}",
            json_quote(&self.driver),
            json_quote(&self.region),
            self.shadow,
            self.ticks,
            self.reconcile_runs,
            self.spot_notices_ingested,
            self.last_tick_unix_ms,
            self.shadow_divergences,
            self.tracked_workers,
            self.active_drains,
            self.region_blackout.to_json(),
            self.rollout.to_json(),
            fn_field
        )
    }
}

pub(crate) struct DaemonMetrics {
    driver: String,
    region: String,
    shadow: bool,
    pub(crate) ticks: AtomicU64,
    pub(crate) reconcile_runs: AtomicU64,
    pub(crate) spot_notices_ingested: AtomicU64,
    pub(crate) last_tick_unix_ms: AtomicU64,
    pub(crate) shadow_divergences: AtomicU64,
    pub(crate) tracked_workers: AtomicUsize,
    pub(crate) active_drains: AtomicUsize,
    region_blackout: Mutex<RegionBlackoutStatusSnapshot>,
    rollout: Mutex<RolloutStatusSnapshot>,
    function_pools: Mutex<Option<FunctionPoolsStatusSnapshot>>,
}

impl DaemonMetrics {
    pub(crate) fn new(config: &AutoscalerCliConfig) -> Self {
        let initial_fn_pools = config
            .api_addr
            .map(|_| FunctionPoolsStatusSnapshot::default());
        Self {
            driver: config.driver.as_str().to_owned(),
            region: config.region.clone(),
            shadow: config.shadow,
            ticks: AtomicU64::new(0),
            reconcile_runs: AtomicU64::new(0),
            spot_notices_ingested: AtomicU64::new(0),
            last_tick_unix_ms: AtomicU64::new(0),
            shadow_divergences: AtomicU64::new(0),
            tracked_workers: AtomicUsize::new(0),
            active_drains: AtomicUsize::new(0),
            region_blackout: Mutex::new(RegionBlackoutStatusSnapshot::default()),
            rollout: Mutex::new(RolloutStatusSnapshot::idle()),
            function_pools: Mutex::new(initial_fn_pools),
        }
    }

    pub(crate) fn set_function_pools(&self, snap: FunctionPoolsStatusSnapshot) {
        let mut guard = self
            .function_pools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(snap);
    }

    pub(crate) fn set_region_blackout(&self, snap: RegionBlackoutStatusSnapshot) {
        let mut guard = self
            .region_blackout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = snap;
    }

    pub(crate) fn set_rollout(&self, snap: RolloutStatusSnapshot) {
        let mut guard = self
            .rollout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = snap;
    }

    pub(crate) fn snapshot(&self) -> DaemonStatusSnapshot {
        let region_blackout = self
            .region_blackout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let rollout = self
            .rollout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let function_pools = self
            .function_pools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        DaemonStatusSnapshot {
            driver: self.driver.clone(),
            region: self.region.clone(),
            shadow: self.shadow,
            ticks: self.ticks.load(Ordering::Acquire),
            reconcile_runs: self.reconcile_runs.load(Ordering::Acquire),
            spot_notices_ingested: self.spot_notices_ingested.load(Ordering::Acquire),
            last_tick_unix_ms: self.last_tick_unix_ms.load(Ordering::Acquire),
            shadow_divergences: self.shadow_divergences.load(Ordering::Acquire),
            tracked_workers: self.tracked_workers.load(Ordering::Acquire),
            active_drains: self.active_drains.load(Ordering::Acquire),
            region_blackout,
            rollout,
            function_pools,
        }
    }
}
