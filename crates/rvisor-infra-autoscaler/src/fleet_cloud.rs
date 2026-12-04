//! Generic hyperscaler [`CloudDriver`] trait modeled on EC2 `CreateFleet` instant mode,
//! injectable [`Clock`] for deterministic simulation / DES backtesting, [`SimulatedCloudDriver`],
//! and [`BareMetalReservationDriver`] (architecture issue #687, Section 3 & Section 5).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::HostArch;

/// Injectable millisecond clock so production autoscaler loops and deterministic DES
/// backtesters execute the exact same compiled code paths.
pub trait Clock: Send + Sync {
    /// Current time in milliseconds since Unix epoch.
    fn now_unix_ms(&self) -> u64;
}

impl<C: Clock + ?Sized> Clock for &C {
    fn now_unix_ms(&self) -> u64 {
        (**self).now_unix_ms()
    }
}

impl<C: Clock + ?Sized> Clock for Arc<C> {
    fn now_unix_ms(&self) -> u64 {
        (**self).now_unix_ms()
    }
}

/// Real wall-clock backed by [`SystemTime::now`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Deterministic manual clock for unit tests and discrete-event simulation (DES).
#[derive(Debug, Default)]
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    /// Construct a [`ManualClock`] starting at `initial_unix_ms`.
    pub fn new(initial_unix_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_unix_ms),
        }
    }

    /// Current timestamp in Unix milliseconds.
    pub fn now(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    /// Advance the clock by `delta_ms` (saturating at `u64::MAX`), returning the new time.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let mut next = 0;
        let _ = self
            .now_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                next = cur.saturating_add(delta_ms);
                Some(next)
            });
        next
    }

    /// Set the clock to an explicit Unix millisecond timestamp.
    pub fn set(&self, unix_ms: u64) {
        self.now_ms.store(unix_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.now()
    }
}

/// Compute purchasing / capacity class for a worker instance.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum CapacityType {
    /// Non-reclaimable cloud on-demand capacity.
    OnDemand,
    /// Reclaimable cloud spot / preemptible capacity.
    Spot,
    /// Fixed 1:1 reserved bare-metal host (non-reclaimable, fixed inventory).
    ReservedBareMetal,
}

impl CapacityType {
    /// Returns `true` if instances of this capacity type may be reclaimed by the provider.
    pub const fn is_reclaimable(self) -> bool {
        matches!(self, Self::Spot)
    }
}

/// Re-export canonical machine catalog types from `rvisor-infra-ami`.
pub use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, CloudProvider as AmiCloudProvider,
    MachineCatalogEntry as AmiMachineCatalogEntry, MachineProfile, NumaGeometry,
};

/// Convert a [`HostArch`] to the canonical `rvisor-infra-ami` architecture string.
pub const fn host_arch_to_ami_str(arch: HostArch) -> &'static str {
    match arch {
        HostArch::Arm64 => ARCH_AARCH64,
        HostArch::X86_64 => ARCH_X86_64,
    }
}

/// Convert a `rvisor-infra-ami` architecture string to [`HostArch`].
pub fn ami_arch_to_host_arch(arch: &str) -> HostArch {
    match arch.to_ascii_lowercase().as_str() {
        "aarch64" | "arm64" => HostArch::Arm64,
        _ => HostArch::X86_64,
    }
}

/// Hardware and pricing specification for a provider machine type.
///
/// Composes [`rvisor_infra_ami::MachineProfile`] (the single source of truth for hardware specs)
/// with autoscaler-specific capacity and pricing metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct MachineCatalogEntry {
    /// Canonical hardware specification (`machine_type`, `arch`, `cpu_millis`, `ram_mib`,
    /// `disk_mib`, `cpu_perf_score`, `numa_nodes`, `gpu_kind`, `gpu_count`).
    pub profile: MachineProfile,
    /// Whether this machine type can be launched as [`CapacityType::Spot`].
    pub supports_spot: bool,
    /// Whether this machine type can be launched as [`CapacityType::OnDemand`].
    pub supports_on_demand: bool,
    /// Reference hourly cost in micro-dollars (`1_000_000` = $1.00/hr).
    pub hourly_cost_micros: u64,
}

/// Alias for [`MachineCatalogEntry`].
pub type InstanceSpec = MachineCatalogEntry;

impl MachineCatalogEntry {
    /// Construct a [`MachineCatalogEntry`] from unified hardware and pricing parameters.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        machine_type: impl Into<String>,
        arch: HostArch,
        cpu_millis: u32,
        memory_mib: u64,
        disk_mib: u64,
        gpu_kind: Option<String>,
        gpu_count: u16,
        cpu_perf_score: u32,
        numa_nodes: u16,
        supports_spot: bool,
        supports_on_demand: bool,
        hourly_cost_micros: u64,
    ) -> Self {
        Self {
            profile: MachineProfile {
                machine_type: machine_type.into(),
                arch: host_arch_to_ami_str(arch).to_owned(),
                cpu_millis,
                ram_mib: memory_mib,
                disk_mib,
                cpu_perf_score: cpu_perf_score as f32,
                numa_nodes,
                gpu_kind,
                gpu_count,
            },
            supports_spot,
            supports_on_demand,
            hourly_cost_micros,
        }
    }

    /// Build an autoscaler [`MachineCatalogEntry`] from a canonical
    /// [`rvisor_infra_ami::MachineCatalogEntry`].
    pub fn from_ami_entry(entry: &AmiMachineCatalogEntry) -> Self {
        let supports_spot = entry.supports_spot();
        // AMI stores millicents (`100_000` = $1.00/hr); autoscaler stores micro-dollars (`1_000_000` = $1.00/hr).
        let hourly_cost_micros = entry.hourly_on_demand_millicents.saturating_mul(10);
        Self {
            profile: entry.profile.clone(),
            supports_spot,
            supports_on_demand: true,
            hourly_cost_micros,
        }
    }

    /// Provider machine type name (e.g. `"c7g.4xlarge"`).
    pub fn machine_type(&self) -> &str {
        self.profile.machine_type.as_str()
    }

    /// Host CPU architecture.
    pub fn arch(&self) -> HostArch {
        ami_arch_to_host_arch(&self.profile.arch)
    }

    /// Total allocatable CPU in millicores (`1000` = 1 vCPU).
    pub const fn cpu_millis(&self) -> u32 {
        self.profile.cpu_millis
    }

    /// Total allocatable memory in MiB.
    pub const fn memory_mib(&self) -> u64 {
        self.profile.ram_mib
    }

    /// Total local ephemeral disk in MiB.
    pub const fn disk_mib(&self) -> u64 {
        self.profile.disk_mib
    }

    /// Optional GPU model identifier.
    pub fn gpu_kind(&self) -> Option<&str> {
        self.profile.gpu_kind.as_deref()
    }

    /// Number of GPUs attached to this machine type.
    pub const fn gpu_count(&self) -> u16 {
        self.profile.gpu_count
    }

    /// Relative CPU performance score for candidate ranking.
    pub fn cpu_perf_score(&self) -> u32 {
        let raw = self.profile.cpu_perf_score;
        if !raw.is_finite() || raw <= 0.0 {
            0
        } else {
            raw.round() as u32
        }
    }

    /// Number of NUMA nodes on the machine.
    pub const fn numa_nodes(&self) -> u16 {
        self.profile.numa_nodes
    }

    /// Machine family prefix derived from `machine_type` (segment before the first `.`).
    pub fn family(&self) -> &str {
        self.profile
            .machine_type
            .split('.')
            .next()
            .unwrap_or(self.profile.machine_type.as_str())
    }

    /// Number of vCPUs accounted against provider vCPU quotas.
    pub const fn vcpus(&self) -> u32 {
        let v = self.profile.cpu_millis.div_ceil(1000);
        if v == 0 { 1 } else { v }
    }

    /// Whether this catalog entry supports the given [`CapacityType`].
    pub const fn supports_capacity(&self, capacity: CapacityType) -> bool {
        match capacity {
            CapacityType::OnDemand => self.supports_on_demand,
            CapacityType::Spot => self.supports_spot,
            CapacityType::ReservedBareMetal => self.supports_on_demand,
        }
    }
}

impl From<&AmiMachineCatalogEntry> for MachineCatalogEntry {
    fn from(entry: &AmiMachineCatalogEntry) -> Self {
        Self::from_ami_entry(entry)
    }
}

/// Remaining vCPU and instance quota for a region or instance family.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct QuotaLimit {
    /// Remaining vCPUs allowed to launch.
    pub remaining_vcpus: u32,
    /// Remaining instances allowed to launch.
    pub remaining_instances: u32,
}

impl QuotaLimit {
    /// Construct a [`QuotaLimit`].
    pub const fn new(remaining_vcpus: u32, remaining_instances: u32) -> Self {
        Self {
            remaining_vcpus,
            remaining_instances,
        }
    }

    /// Maximum number of instances of `vcpus_per_instance` that fit within this limit.
    pub const fn max_instances(&self, vcpus_per_instance: u32) -> u32 {
        let per = if vcpus_per_instance == 0 {
            1
        } else {
            vcpus_per_instance
        };
        let by_vcpu = self.remaining_vcpus / per;
        if by_vcpu < self.remaining_instances {
            by_vcpu
        } else {
            self.remaining_instances
        }
    }

    /// Deduct `count` instances of `vcpus_per_instance` (saturating at 0).
    pub fn consume(&mut self, vcpus_per_instance: u32, count: u32) {
        let vcpus = vcpus_per_instance.saturating_mul(count);
        self.remaining_vcpus = self.remaining_vcpus.saturating_sub(vcpus);
        self.remaining_instances = self.remaining_instances.saturating_sub(count);
    }

    /// Restore `count` instances of `vcpus_per_instance` (saturating at `u32::MAX`).
    pub fn release(&mut self, vcpus_per_instance: u32, count: u32) {
        let vcpus = vcpus_per_instance.saturating_mul(count);
        self.remaining_vcpus = self.remaining_vcpus.saturating_add(vcpus);
        self.remaining_instances = self.remaining_instances.saturating_add(count);
    }
}

/// Per-region and optional per-family remaining cloud quotas for `OnDemand` and `Spot`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CloudQuota {
    /// Regional remaining on-demand (and bare-metal reservation) quota.
    pub on_demand: QuotaLimit,
    /// Regional remaining spot quota.
    pub spot: QuotaLimit,
    /// Optional per-family on-demand quota overrides (e.g. `"c7g"`, `"g5"`).
    pub per_family_on_demand: BTreeMap<String, QuotaLimit>,
    /// Optional per-family spot quota overrides.
    pub per_family_spot: BTreeMap<String, QuotaLimit>,
}

impl CloudQuota {
    /// Maximum number of instances of `entry` that may be launched under `capacity` without
    /// exceeding either regional or per-family quotas.
    pub fn max_launchable(&self, entry: &MachineCatalogEntry, capacity: CapacityType) -> u32 {
        let vcpus = entry.vcpus();
        let family = entry.family();
        let (regional, family_map) = match capacity {
            CapacityType::OnDemand | CapacityType::ReservedBareMetal => {
                (self.on_demand, &self.per_family_on_demand)
            }
            CapacityType::Spot => (self.spot, &self.per_family_spot),
        };
        let mut cap = regional.max_instances(vcpus);
        if let Some(family_limit) = family_map.get(family) {
            cap = cap.min(family_limit.max_instances(vcpus));
        }
        cap
    }

    /// Deduct `count` launched instances of `entry` under `capacity`.
    pub fn consume(&mut self, entry: &MachineCatalogEntry, capacity: CapacityType, count: u32) {
        if count == 0 {
            return;
        }
        let vcpus = entry.vcpus();
        let family = entry.family();
        let (regional, family_map) = match capacity {
            CapacityType::OnDemand | CapacityType::ReservedBareMetal => {
                (&mut self.on_demand, &mut self.per_family_on_demand)
            }
            CapacityType::Spot => (&mut self.spot, &mut self.per_family_spot),
        };
        regional.consume(vcpus, count);
        if let Some(family_limit) = family_map.get_mut(family) {
            family_limit.consume(vcpus, count);
        }
    }

    /// Restore `count` terminated instances of `entry` under `capacity`.
    pub fn release(&mut self, entry: &MachineCatalogEntry, capacity: CapacityType, count: u32) {
        if count == 0 {
            return;
        }
        let vcpus = entry.vcpus();
        let family = entry.family();
        let (regional, family_map) = match capacity {
            CapacityType::OnDemand | CapacityType::ReservedBareMetal => {
                (&mut self.on_demand, &mut self.per_family_on_demand)
            }
            CapacityType::Spot => (&mut self.spot, &mut self.per_family_spot),
        };
        regional.release(vcpus, count);
        if let Some(family_limit) = family_map.get_mut(family) {
            family_limit.release(vcpus, count);
        }
    }
}

/// Cloud-side instance lifecycle state reported by [`CloudDriver::list_instances`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ProviderInstanceState {
    Pending,
    Running,
    Stopping,
    Terminated,
}

/// Cloud instance descriptor returned by [`CloudDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloudInstance {
    /// Cloud provider instance identifier (e.g. `"i-0123456789abcdef0"`).
    pub instance_id: String,
    /// Machine type name matching an entry in [`CloudDriver::catalog`].
    pub machine_type: String,
    /// Purchasing / capacity type of this instance.
    pub capacity_type: CapacityType,
    /// Cloud region name.
    pub region: String,
    /// Availability zone within `region`.
    pub availability_zone: String,
    /// Current provider-observed instance state.
    pub provider_state: ProviderInstanceState,
    /// Unix millisecond timestamp when the instance was launched.
    pub launched_at_unix_ms: u64,
    /// Optional `worker_id` tag attached to the instance.
    pub worker_id: Option<String>,
    /// Arbitrary key-value labels/tags on the instance.
    pub labels: BTreeMap<String, String>,
}

/// Fleet launch request modeled on EC2 `CreateFleet` instant mode (no ASGs).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetLaunchRequest {
    /// Target number of instances to launch synchronously.
    pub target_count: u32,
    /// Ordered candidate machine types to attempt (first available wins).
    pub candidate_machine_types: Vec<String>,
    /// Requested capacity class (`OnDemand`, `Spot`, or `ReservedBareMetal`).
    pub capacity_type: CapacityType,
    /// Target region (must match the driver's region).
    pub region: String,
    /// Caller-supplied idempotency token preventing duplicate launches on retry.
    pub idempotency_token: String,
}

/// Per-machine-type insufficient capacity error returned alongside a partial or empty launch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InsufficientCapacityError {
    pub machine_type: String,
    pub capacity_type: CapacityType,
    pub reason: String,
}

/// Result of a [`CloudDriver::launch_fleet`] call.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetLaunchResult {
    /// Instances successfully launched in this call.
    pub launched: Vec<CloudInstance>,
    /// Per-candidate insufficient capacity errors encountered while fulfilling `target_count`.
    pub insufficient_capacity: Vec<InsufficientCapacityError>,
}

/// Errors produced by a [`CloudDriver`] implementation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CloudError {
    /// Request region did not match the driver's configured region.
    RegionMismatch { expected: String, actual: String },
    /// Launch exceeded available cloud quota.
    QuotaExceeded {
        capacity_type: CapacityType,
        requested: u32,
        available: u32,
    },
    /// Provider reported insufficient capacity / stockout for the requested instances.
    InsufficientCapacity(String),
    /// Provider API rate-limited the request (e.g. HTTP 429).
    RateLimited(String),
    /// Candidate machine type is not present in the driver's catalog.
    UnknownMachineType(String),
    /// Malformed request (e.g. empty candidate list or zero target count).
    InvalidRequest(String),
    /// Provider API temporarily unavailable.
    ProviderUnavailable(String),
    /// Internal driver error.
    Internal(String),
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RegionMismatch { expected, actual } => {
                write!(
                    f,
                    "cloud region mismatch: expected `{expected}`, got `{actual}`"
                )
            }
            Self::QuotaExceeded {
                capacity_type,
                requested,
                available,
            } => write!(
                f,
                "cloud quota exceeded for {capacity_type:?}: requested {requested}, available {available}"
            ),
            Self::InsufficientCapacity(msg) => write!(f, "insufficient cloud capacity: {msg}"),
            Self::RateLimited(msg) => write!(f, "cloud provider rate limited: {msg}"),
            Self::UnknownMachineType(mt) => write!(f, "unknown machine type `{mt}`"),
            Self::InvalidRequest(msg) => write!(f, "invalid cloud request: {msg}"),
            Self::ProviderUnavailable(msg) => write!(f, "cloud provider unavailable: {msg}"),
            Self::Internal(msg) => write!(f, "internal cloud driver error: {msg}"),
        }
    }
}

impl std::error::Error for CloudError {}

/// Generic hyperscaler cloud driver interface (#687 Section 3).
///
/// Modeled on EC2 `CreateFleet` instant mode: direct synchronous fleet launch and instance
/// termination with explicit catalog and quota visibility (no cloud ASGs).
pub trait CloudDriver: Send + Sync {
    /// Provider identifier (e.g. `"aws"`, `"gcp"`, `"simulated"`, `"bare-metal"`).
    fn provider(&self) -> &str;

    /// Region managed by this driver instance.
    fn region(&self) -> &str;

    /// List all known instances in this region.
    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError>;

    /// Static/cached machine catalog supported in this region.
    fn catalog(&self) -> &[MachineCatalogEntry];

    /// Current remaining regional and per-family quotas.
    fn quotas(&self) -> Result<CloudQuota, CloudError>;

    /// Synchronously launch up to `req.target_count` instances across `req.candidate_machine_types`.
    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError>;

    /// Terminate the specified provider instance IDs, returning the IDs accepted for termination.
    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError>;
}

/// Pending simulated spot interruption notice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimulatedSpotInterruption {
    pub instance_id: String,
    pub deadline_unix_ms: u64,
}

#[derive(Debug)]
struct SimulatedCloudState {
    quotas: CloudQuota,
    instances: BTreeMap<String, CloudInstance>,
    next_seq: u64,
    /// Optional per-(machine_type, capacity_type) available capacity cap (simulates ICE / spot shortage).
    capacity_caps: BTreeMap<(String, CapacityType), u32>,
    /// Idempotency cache mapping `idempotency_token` -> previous result.
    idempotency_cache: BTreeMap<String, FleetLaunchResult>,
    /// Injected spot interruption notices waiting to be consumed by a driver harness.
    spot_interruptions: Vec<SimulatedSpotInterruption>,
    /// Observability counters for tests.
    launch_calls: u64,
    terminate_calls: u64,
    /// Whether newly launched instances start immediately as `Running` (default `Pending`).
    launch_as_running: bool,
}

/// Deterministic in-memory [`CloudDriver`] supporting quota exhaustion, spot capacity shortages,
/// spot interruption injection, and full instance lifecycle manipulation for tests and DES.
pub struct SimulatedCloudDriver {
    provider_name: String,
    region: String,
    availability_zones: Vec<String>,
    catalog: Vec<MachineCatalogEntry>,
    clock: Arc<dyn Clock>,
    state: Mutex<SimulatedCloudState>,
}

impl fmt::Debug for SimulatedCloudDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimulatedCloudDriver")
            .field("provider_name", &self.provider_name)
            .field("region", &self.region)
            .field("catalog_len", &self.catalog.len())
            .finish()
    }
}

impl SimulatedCloudDriver {
    /// Construct a new [`SimulatedCloudDriver`].
    pub fn new(
        region: impl Into<String>,
        catalog: Vec<MachineCatalogEntry>,
        quotas: CloudQuota,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let region = region.into();
        let az_a = format!("{region}a");
        let az_b = format!("{region}b");
        Self {
            provider_name: "simulated".to_owned(),
            region,
            availability_zones: vec![az_a, az_b],
            catalog,
            clock,
            state: Mutex::new(SimulatedCloudState {
                quotas,
                instances: BTreeMap::new(),
                next_seq: 1,
                capacity_caps: BTreeMap::new(),
                idempotency_cache: BTreeMap::new(),
                spot_interruptions: Vec::new(),
                launch_calls: 0,
                terminate_calls: 0,
                launch_as_running: false,
            }),
        }
    }

    /// Configure whether newly launched instances start in `Running` instead of `Pending`.
    pub fn set_launch_as_running(&self, launch_as_running: bool) {
        self.lock_state().launch_as_running = launch_as_running;
    }

    /// Set a capacity cap for `(machine_type, capacity_type)` (use `0` to simulate a complete
    /// spot or on-demand capacity shortage / ICE).
    pub fn set_capacity_cap(
        &self,
        machine_type: impl Into<String>,
        capacity_type: CapacityType,
        available: u32,
    ) {
        self.lock_state()
            .capacity_caps
            .insert((machine_type.into(), capacity_type), available);
    }

    /// Clear any capacity cap previously configured for `(machine_type, capacity_type)`.
    pub fn clear_capacity_cap(&self, machine_type: &str, capacity_type: CapacityType) {
        self.lock_state()
            .capacity_caps
            .remove(&(machine_type.to_owned(), capacity_type));
    }

    /// Update remaining quotas dynamically (for testing mid-flight quota exhaustion or increases).
    pub fn set_quotas(&self, quotas: CloudQuota) {
        self.lock_state().quotas = quotas;
    }

    /// Insert a pre-existing cloud instance (e.g. an orphaned instance present before startup
    /// reconciliation).
    pub fn insert_instance(&self, instance: CloudInstance) {
        self.lock_state()
            .instances
            .insert(instance.instance_id.clone(), instance);
    }

    /// Update an instance's provider state. Returns `true` if the instance existed.
    pub fn set_instance_state(&self, instance_id: &str, state: ProviderInstanceState) -> bool {
        let mut guard = self.lock_state();
        if let Some(inst) = guard.instances.get_mut(instance_id) {
            inst.provider_state = state;
            true
        } else {
            false
        }
    }

    /// Attach or clear a `worker_id` tag on an instance.
    pub fn set_worker_id(&self, instance_id: &str, worker_id: Option<String>) -> bool {
        let mut guard = self.lock_state();
        if let Some(inst) = guard.instances.get_mut(instance_id) {
            inst.worker_id = worker_id;
            true
        } else {
            false
        }
    }

    /// Remove an instance from cloud listings entirely (simulating cloud disappearance).
    pub fn remove_instance(&self, instance_id: &str) -> Option<CloudInstance> {
        self.lock_state().instances.remove(instance_id)
    }

    /// Inject a simulated spot interruption notice for `instance_id`.
    pub fn inject_spot_interruption(&self, instance_id: impl Into<String>, deadline_unix_ms: u64) {
        self.lock_state()
            .spot_interruptions
            .push(SimulatedSpotInterruption {
                instance_id: instance_id.into(),
                deadline_unix_ms,
            });
    }

    /// Drain all pending simulated spot interruption notices.
    pub fn drain_spot_interruptions(&self) -> Vec<SimulatedSpotInterruption> {
        std::mem::take(&mut self.lock_state().spot_interruptions)
    }

    /// Number of [`CloudDriver::launch_fleet`] calls received.
    pub fn launch_calls(&self) -> u64 {
        self.lock_state().launch_calls
    }

    /// Number of [`CloudDriver::terminate_instances`] calls received.
    pub fn terminate_calls(&self) -> u64 {
        self.lock_state().terminate_calls
    }

    fn lock_state(&self) -> MutexGuard<'_, SimulatedCloudState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn catalog_entry(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.catalog
            .iter()
            .find(|entry| entry.machine_type() == machine_type)
    }
}

impl CloudDriver for SimulatedCloudDriver {
    fn provider(&self) -> &str {
        self.provider_name.as_str()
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

        // Validate all candidates exist in catalog up front.
        for mt in &req.candidate_machine_types {
            if self.catalog_entry(mt).is_none() {
                return Err(CloudError::UnknownMachineType(mt.clone()));
            }
        }

        let mut guard = self.lock_state();
        guard.launch_calls = guard.launch_calls.saturating_add(1);

        if !req.idempotency_token.is_empty()
            && let Some(cached) = guard.idempotency_cache.get(&req.idempotency_token)
        {
            return Ok(cached.clone());
        }

        let mut remaining = req.target_count;
        let mut launched = Vec::new();
        let mut insufficient_capacity = Vec::new();
        let now_ms = self.clock.now_unix_ms();

        for mt in &req.candidate_machine_types {
            if remaining == 0 {
                break;
            }
            let Some(entry) = self.catalog_entry(mt) else {
                continue;
            };
            if !entry.supports_capacity(req.capacity_type) {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: format!(
                        "machine type `{mt}` does not support {:?}",
                        req.capacity_type
                    ),
                });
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

            let cap_key = (mt.clone(), req.capacity_type);
            let pool_cap = guard
                .capacity_caps
                .get(&cap_key)
                .copied()
                .unwrap_or(u32::MAX);
            if pool_cap == 0 {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: "insufficient cloud capacity".to_owned(),
                });
                continue;
            }

            let to_launch = remaining.min(quota_cap).min(pool_cap);
            if to_launch < remaining && pool_cap < remaining {
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    reason: format!("partial capacity: only {to_launch} available"),
                });
            }

            guard.quotas.consume(entry, req.capacity_type, to_launch);
            if let Some(cap) = guard.capacity_caps.get_mut(&cap_key) {
                *cap = cap.saturating_sub(to_launch);
            }

            let initial_state = if guard.launch_as_running {
                ProviderInstanceState::Running
            } else {
                ProviderInstanceState::Pending
            };

            for _ in 0..to_launch {
                let seq = guard.next_seq;
                guard.next_seq = guard.next_seq.saturating_add(1);
                let az =
                    self.availability_zones[(seq as usize) % self.availability_zones.len()].clone();
                let instance_id = format!("sim-{}-{seq:06}", self.region);
                let inst = CloudInstance {
                    instance_id: instance_id.clone(),
                    machine_type: mt.clone(),
                    capacity_type: req.capacity_type,
                    region: self.region.clone(),
                    availability_zone: az,
                    provider_state: initial_state,
                    launched_at_unix_ms: now_ms,
                    worker_id: None,
                    labels: BTreeMap::new(),
                };
                guard.instances.insert(instance_id, inst.clone());
                launched.push(inst);
            }

            remaining = remaining.saturating_sub(to_launch);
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
        guard.terminate_calls = guard.terminate_calls.saturating_add(1);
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

/// Fixed bare-metal host entry in a [`BareMetalReservationDriver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BareMetalHostSlot {
    /// Stable host / instance identifier (e.g. `"bm-us-east-01"`).
    pub host_id: String,
    /// Machine type matching an entry in the driver's catalog.
    pub machine_type: String,
    /// Availability zone / rack identifier.
    pub availability_zone: String,
    /// SSH endpoint (e.g. `"10.0.1.11:22"`).
    pub ssh_endpoint: String,
    /// Static host labels.
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug)]
struct BareMetalState {
    /// Currently claimed host IDs mapped to their `CloudInstance` representation.
    claimed: BTreeMap<String, CloudInstance>,
    /// Idempotency cache mapping `idempotency_token` -> previous result.
    idempotency_cache: BTreeMap<String, FleetLaunchResult>,
}

/// Dedicated 1:1 SSH bare-metal fixed-reservation adapter implementing [`CloudDriver`].
///
/// Never launches or terminates cloud VMs: `launch_fleet` claims free slots from the fixed
/// reservation inventory (always reporting [`CapacityType::ReservedBareMetal`]), and
/// `terminate_instances` releases claimed slots back to the available pool.
pub struct BareMetalReservationDriver {
    region: String,
    catalog: Vec<MachineCatalogEntry>,
    inventory: Vec<BareMetalHostSlot>,
    clock: Arc<dyn Clock>,
    state: Mutex<BareMetalState>,
}

impl fmt::Debug for BareMetalReservationDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BareMetalReservationDriver")
            .field("region", &self.region)
            .field("inventory_len", &self.inventory.len())
            .finish()
    }
}

impl BareMetalReservationDriver {
    /// Construct a [`BareMetalReservationDriver`] with a fixed inventory of reserved hosts.
    ///
    /// Duplicate `host_id`s are deduplicated in deterministic first-seen order so `total_slots()`
    /// and `quotas()` accurately reflect the unique host inventory.
    pub fn new(
        region: impl Into<String>,
        catalog: Vec<MachineCatalogEntry>,
        inventory: Vec<BareMetalHostSlot>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let mut seen_host_ids: BTreeSet<String> = BTreeSet::new();
        let inventory: Vec<BareMetalHostSlot> = inventory
            .into_iter()
            .filter(|slot| seen_host_ids.insert(slot.host_id.clone()))
            .collect();
        Self {
            region: region.into(),
            catalog,
            inventory,
            clock,
            state: Mutex::new(BareMetalState {
                claimed: BTreeMap::new(),
                idempotency_cache: BTreeMap::new(),
            }),
        }
    }

    /// Total fixed host inventory size.
    pub fn total_slots(&self) -> usize {
        self.inventory.len()
    }

    /// Number of currently claimed host slots.
    pub fn claimed_slots(&self) -> usize {
        self.lock_state().claimed.len()
    }

    /// Number of currently free host slots.
    pub fn available_slots(&self) -> usize {
        self.inventory
            .len()
            .saturating_sub(self.lock_state().claimed.len())
    }

    fn lock_state(&self) -> MutexGuard<'_, BareMetalState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn catalog_entry(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.catalog
            .iter()
            .find(|entry| entry.machine_type() == machine_type)
    }
}

impl CloudDriver for BareMetalReservationDriver {
    fn provider(&self) -> &str {
        "bare-metal"
    }

    fn region(&self) -> &str {
        self.region.as_str()
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self.lock_state().claimed.values().cloned().collect())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        let guard = self.lock_state();
        let mut total_vcpus: u32 = 0;
        let mut total_instances: u32 = 0;
        let mut per_family: BTreeMap<String, QuotaLimit> = BTreeMap::new();

        for slot in &self.inventory {
            if guard.claimed.contains_key(&slot.host_id) {
                continue;
            }
            if let Some(entry) = self.catalog_entry(&slot.machine_type) {
                let vcpus = entry.vcpus();
                total_vcpus = total_vcpus.saturating_add(vcpus);
                total_instances = total_instances.saturating_add(1);
                let fam = per_family.entry(entry.family().to_owned()).or_default();
                fam.remaining_vcpus = fam.remaining_vcpus.saturating_add(vcpus);
                fam.remaining_instances = fam.remaining_instances.saturating_add(1);
            }
        }

        Ok(CloudQuota {
            on_demand: QuotaLimit::new(total_vcpus, total_instances),
            spot: QuotaLimit::default(),
            per_family_on_demand: per_family,
            per_family_spot: BTreeMap::new(),
        })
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
        for mt in &req.candidate_machine_types {
            if self.catalog_entry(mt).is_none() {
                return Err(CloudError::UnknownMachineType(mt.clone()));
            }
        }

        let mut guard = self.lock_state();
        if !req.idempotency_token.is_empty()
            && let Some(cached) = guard.idempotency_cache.get(&req.idempotency_token)
        {
            return Ok(cached.clone());
        }

        // Bare-metal reservations never serve Spot capacity.
        if req.capacity_type == CapacityType::Spot {
            let insufficient_capacity = req
                .candidate_machine_types
                .iter()
                .map(|mt| InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: CapacityType::Spot,
                    reason: "bare-metal reservation driver does not support spot capacity"
                        .to_owned(),
                })
                .collect();
            let result = FleetLaunchResult {
                launched: Vec::new(),
                insufficient_capacity,
            };
            if !req.idempotency_token.is_empty() {
                guard
                    .idempotency_cache
                    .insert(req.idempotency_token.clone(), result.clone());
            }
            return Ok(result);
        }

        let now_ms = self.clock.now_unix_ms();
        let mut remaining = req.target_count;
        let mut launched = Vec::new();
        let mut insufficient_capacity = Vec::new();
        let mut claimed_now: BTreeSet<String> = BTreeSet::new();

        for mt in &req.candidate_machine_types {
            if remaining == 0 {
                break;
            }
            let mut claimed_for_type = 0u32;
            for slot in &self.inventory {
                if remaining == 0 {
                    break;
                }
                if slot.machine_type != *mt {
                    continue;
                }
                if guard.claimed.contains_key(&slot.host_id) || claimed_now.contains(&slot.host_id)
                {
                    continue;
                }
                let mut labels = slot.labels.clone();
                labels.insert("ssh_endpoint".to_owned(), slot.ssh_endpoint.clone());
                let inst = CloudInstance {
                    instance_id: slot.host_id.clone(),
                    machine_type: slot.machine_type.clone(),
                    capacity_type: CapacityType::ReservedBareMetal,
                    region: self.region.clone(),
                    availability_zone: slot.availability_zone.clone(),
                    provider_state: ProviderInstanceState::Running,
                    launched_at_unix_ms: now_ms,
                    worker_id: None,
                    labels,
                };
                claimed_now.insert(slot.host_id.clone());
                guard.claimed.insert(slot.host_id.clone(), inst.clone());
                launched.push(inst);
                claimed_for_type = claimed_for_type.saturating_add(1);
                remaining = remaining.saturating_sub(1);
            }
            if remaining > 0 {
                let reason = if claimed_for_type == 0 {
                    "no free bare-metal reservation slots for machine type".to_owned()
                } else {
                    format!(
                        "partial bare-metal capacity: only {claimed_for_type} free slots available"
                    )
                };
                insufficient_capacity.push(InsufficientCapacityError {
                    machine_type: mt.clone(),
                    capacity_type: CapacityType::ReservedBareMetal,
                    reason,
                });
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
        let mut released = Vec::new();
        for id in ids {
            if guard.claimed.remove(id).is_some() {
                released.push(id.clone());
            }
        }
        Ok(released)
    }
}
