//! Simulated cloud driver used inside the DES backtester.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::scenario::SimCloudProfile;
use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, InsufficientCapacityError, MachineCatalogEntry, ManualClock,
    ProviderInstanceState,
};

#[derive(Debug)]
struct DesCloudState {
    quotas: CloudQuota,
    instances: BTreeMap<String, CloudInstance>,
    next_seq: u64,
    /// Regional `(machine_type, capacity_type)` temporary capacity caps (stockout windows).
    regional_caps: BTreeMap<(String, CapacityType), u32>,
    /// Per-AZ `(az, machine_type, capacity_type)` temporary capacity caps.
    az_caps: BTreeMap<(String, String, CapacityType), u32>,
    /// Stockout cooldowns: `(machine_type, capacity_type) -> cooldown_until_ms`.
    stockout_cooldowns: BTreeMap<(String, CapacityType), u64>,
    /// Whether the region is currently in blackout.
    region_blackout: bool,
    /// Idempotency cache.
    idempotency_cache: BTreeMap<String, FleetLaunchResult>,
}

#[derive(Clone)]
pub(crate) struct DesCloudDriver {
    region: String,
    availability_zones: Vec<String>,
    catalog: Vec<MachineCatalogEntry>,
    static_az_caps: BTreeMap<(String, String), u32>,
    stockout_cooldown_ms: u64,
    clock: Arc<ManualClock>,
    state: Arc<Mutex<DesCloudState>>,
}

impl DesCloudDriver {
    pub(crate) fn new(profile: &SimCloudProfile, clock: Arc<ManualClock>) -> Self {
        let mut static_az_caps = BTreeMap::new();
        for class in &profile.classes {
            for (az, &cap) in &class.az_capacity_caps {
                static_az_caps.insert(
                    (az.clone(), class.catalog_entry.machine_type().to_owned()),
                    cap,
                );
            }
        }
        Self {
            region: profile.region.clone(),
            availability_zones: profile.availability_zones.clone(),
            catalog: profile.catalog(),
            static_az_caps,
            stockout_cooldown_ms: profile.stockout_cooldown_ms,
            clock,
            state: Arc::new(Mutex::new(DesCloudState {
                quotas: profile.initial_quotas.clone(),
                instances: BTreeMap::new(),
                next_seq: 1,
                regional_caps: BTreeMap::new(),
                az_caps: BTreeMap::new(),
                stockout_cooldowns: BTreeMap::new(),
                region_blackout: false,
                idempotency_cache: BTreeMap::new(),
            })),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, DesCloudState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn catalog_entry(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.catalog
            .iter()
            .find(|entry| entry.machine_type() == machine_type)
    }

    pub(crate) fn set_stockout_cap(
        &self,
        machine_type: String,
        capacity_type: CapacityType,
        availability_zone: Option<String>,
        available_cap: u32,
    ) {
        let mut guard = self.lock_state();
        if let Some(az) = availability_zone {
            guard
                .az_caps
                .insert((az, machine_type, capacity_type), available_cap);
        } else {
            guard
                .regional_caps
                .insert((machine_type, capacity_type), available_cap);
        }
    }

    pub(crate) fn clear_stockout_cap(
        &self,
        machine_type: &str,
        capacity_type: CapacityType,
        availability_zone: Option<&str>,
    ) {
        let mut guard = self.lock_state();
        if let Some(az) = availability_zone {
            guard
                .az_caps
                .remove(&(az.to_owned(), machine_type.to_owned(), capacity_type));
        } else {
            guard
                .regional_caps
                .remove(&(machine_type.to_owned(), capacity_type));
        }
        guard
            .stockout_cooldowns
            .remove(&(machine_type.to_owned(), capacity_type));
    }

    pub(crate) fn set_region_blackout(&self, blackout: bool) {
        self.lock_state().region_blackout = blackout;
    }

    pub(crate) fn set_instance_state(&self, instance_id: &str, state: ProviderInstanceState) {
        let mut guard = self.lock_state();
        if let Some(inst) = guard.instances.get_mut(instance_id) {
            inst.provider_state = state;
        }
    }

    pub(crate) fn seed_initial_instance(
        &self,
        machine_type: &str,
        capacity_type: CapacityType,
        now_ms: u64,
    ) -> Option<CloudInstance> {
        if self.availability_zones.is_empty() {
            return None;
        }
        let entry = self.catalog_entry(machine_type)?.clone();
        let mut guard = self.lock_state();
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let az = self.availability_zones[(seq as usize) % self.availability_zones.len()].clone();
        let instance_id = format!("des-{}-{seq:06}", self.region);
        guard.quotas.consume(&entry, capacity_type, 1);
        let inst = CloudInstance {
            instance_id: instance_id.clone(),
            machine_type: entry.machine_type().to_owned(),
            capacity_type,
            region: self.region.clone(),
            availability_zone: az,
            provider_state: ProviderInstanceState::Running,
            launched_at_unix_ms: now_ms,
            worker_id: Some(format!("worker-{seq:06}")),
            labels: BTreeMap::new(),
        };
        guard.instances.insert(instance_id, inst.clone());
        Some(inst)
    }

    pub(crate) fn force_terminate_instance(&self, instance_id: &str) {
        let mut guard = self.lock_state();
        let release_info = guard.instances.get_mut(instance_id).and_then(|inst| {
            if inst.provider_state == ProviderInstanceState::Terminated {
                None
            } else {
                inst.provider_state = ProviderInstanceState::Terminated;
                Some((inst.machine_type.clone(), inst.capacity_type))
            }
        });
        if let Some((machine_type, capacity_type)) = release_info
            && let Some(entry) = self.catalog_entry(&machine_type)
        {
            guard.quotas.release(entry, capacity_type, 1);
        }
    }
}

impl CloudDriver for DesCloudDriver {
    fn provider(&self) -> &str {
        "des-simulated"
    }

    fn region(&self) -> &str {
        self.region.as_str()
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self.lock_state().instances.values().cloned().collect())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        Ok(self.lock_state().quotas.clone())
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        if req.region != self.region {
            return Err(CloudError::RegionMismatch {
                expected: self.region.clone(),
                actual: req.region.clone(),
            });
        }
        if req.target_count == 0 {
            return Err(CloudError::InvalidRequest(
                "target_count must be > 0".to_owned(),
            ));
        }
        if req.candidate_machine_types.is_empty() {
            return Err(CloudError::InvalidRequest(
                "candidate_machine_types must not be empty".to_owned(),
            ));
        }
        if self.availability_zones.is_empty() {
            return Err(CloudError::InvalidRequest(
                "no availability zones configured".to_owned(),
            ));
        }

        let mut guard = self.lock_state();
        if guard.region_blackout {
            return Err(CloudError::ProviderUnavailable(format!(
                "region `{}` is in blackout",
                self.region
            )));
        }

        if !req.idempotency_token.is_empty()
            && let Some(cached) = guard.idempotency_cache.get(&req.idempotency_token)
        {
            return Ok(cached.clone());
        }

        let now_ms = self.clock.now_unix_ms();
        let mut remaining = req.target_count;
        let mut launched = Vec::new();
        let mut insufficient_capacity = Vec::new();

        for mt in &req.candidate_machine_types {
            if remaining == 0 {
                break;
            }
            let Some(entry) = self.catalog_entry(mt) else {
                return Err(CloudError::UnknownMachineType(mt.clone()));
            };
            if !entry.supports_capacity(req.capacity_type) {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: format!("unsupported capacity type {:?}", req.capacity_type),
                });
                continue;
            }

            let pool_key = (mt.clone(), req.capacity_type);
            if let Some(&cooldown_until) = guard.stockout_cooldowns.get(&pool_key)
                && now_ms < cooldown_until
            {
                // Still in stockout cooldown; skip straight to fallback candidate.
                continue;
            }

            let quota_cap = guard.quotas.max_launchable(entry, req.capacity_type);
            if quota_cap == 0 {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: "quota exhausted".to_owned(),
                });
                continue;
            }

            let regional_cap = guard
                .regional_caps
                .get(&pool_key)
                .copied()
                .unwrap_or(u32::MAX);
            if regional_cap == 0 {
                guard
                    .stockout_cooldowns
                    .insert(pool_key, now_ms.saturating_add(self.stockout_cooldown_ms));
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: "regional stockout".to_owned(),
                });
                continue;
            }

            let mut to_launch_here = remaining.min(quota_cap).min(regional_cap);
            let mut launched_for_mt = 0u32;

            while to_launch_here > 0 {
                // Pick an AZ round-robin that has capacity for this class.
                let start_idx = (guard.next_seq as usize) % self.availability_zones.len();
                let mut chosen_az: Option<String> = None;
                for offset in 0..self.availability_zones.len() {
                    let az = &self.availability_zones
                        [(start_idx + offset) % self.availability_zones.len()];
                    let dyn_cap = guard
                        .az_caps
                        .get(&(az.clone(), mt.clone(), req.capacity_type))
                        .copied()
                        .unwrap_or(u32::MAX);
                    if dyn_cap == 0 {
                        continue;
                    }
                    if let Some(&static_cap) = self.static_az_caps.get(&(az.clone(), mt.clone())) {
                        let live_in_az = guard
                            .instances
                            .values()
                            .filter(|i| {
                                i.provider_state != ProviderInstanceState::Terminated
                                    && i.availability_zone == *az
                                    && i.machine_type == *mt
                            })
                            .count() as u32;
                        if live_in_az >= static_cap {
                            continue;
                        }
                    }
                    chosen_az = Some(az.clone());
                    break;
                }

                let Some(az) = chosen_az else {
                    guard.stockout_cooldowns.insert(
                        pool_key.clone(),
                        now_ms.saturating_add(self.stockout_cooldown_ms),
                    );
                    insufficient_capacity.push(InsufficientCapacityError {
                        machine_type: mt.clone(),
                        capacity_type: req.capacity_type,
                        reason: "all AZs at capacity cap".to_owned(),
                    });
                    break;
                };

                if let Some(cap) =
                    guard
                        .az_caps
                        .get_mut(&(az.clone(), mt.clone(), req.capacity_type))
                {
                    *cap = cap.saturating_sub(1);
                }

                let seq = guard.next_seq;
                guard.next_seq = guard.next_seq.saturating_add(1);
                let instance_id = format!("des-{}-{seq:06}", self.region);
                let inst = CloudInstance {
                    instance_id: instance_id.clone(),
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    region: self.region.clone(),
                    availability_zone: az,
                    provider_state: ProviderInstanceState::Pending,
                    launched_at_unix_ms: now_ms,
                    worker_id: Some(format!("worker-{seq:06}")),
                    labels: BTreeMap::new(),
                };
                guard.instances.insert(instance_id, inst.clone());
                launched.push(inst);
                launched_for_mt = launched_for_mt.saturating_add(1);
                to_launch_here = to_launch_here.saturating_sub(1);
            }

            if launched_for_mt > 0 {
                guard
                    .quotas
                    .consume(entry, req.capacity_type, launched_for_mt);
                if let Some(cap) = guard.regional_caps.get_mut(&pool_key) {
                    *cap = cap.saturating_sub(launched_for_mt);
                }
                remaining = remaining.saturating_sub(launched_for_mt);
            }
        }

        let result = FleetLaunchResult {
            launched,
            insufficient_capacity,
        };
        if !req.idempotency_token.is_empty() {
            guard
                .idempotency_cache
                .insert(req.idempotency_token.clone(), result.clone());
        }
        Ok(result)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        let mut guard = self.lock_state();
        let mut terminated = Vec::new();
        for id in ids {
            let release_info = guard.instances.get_mut(id).and_then(|inst| {
                if inst.provider_state == ProviderInstanceState::Terminated {
                    None
                } else {
                    inst.provider_state = ProviderInstanceState::Terminated;
                    Some((inst.machine_type.clone(), inst.capacity_type))
                }
            });
            if let Some((machine_type, capacity_type)) = release_info {
                if let Some(entry) = self.catalog_entry(&machine_type) {
                    guard.quotas.release(entry, capacity_type, 1);
                }
                terminated.push(id.clone());
            }
        }
        Ok(terminated)
    }
}

// ---------------------------------------------------------------------------
// Discrete Event Queue Types
// ---------------------------------------------------------------------------
