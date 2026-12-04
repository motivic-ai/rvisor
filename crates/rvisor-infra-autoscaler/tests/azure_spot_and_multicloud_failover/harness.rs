use rvisor_infra_autoscaler::azure_spot::{
    AzureAuthConfig, AzureHttpRequest, AzureHttpResponse, AzureHttpTransport, AzureSpotConfig,
};
use rvisor_infra_autoscaler::fleet_cloud::{
    CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest, FleetLaunchResult,
    MachineCatalogEntry, QuotaLimit,
};
use rvisor_infra_autoscaler::gcp_spot::{GcpHttpResponse, GcpHttpTransport};
use rvisor_protocol::HostArch;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ============================================================================
// Shared test helpers & offline mock transports
// ============================================================================

fn azure_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry::new(
            "Standard_D8s_v5".to_owned(),
            HostArch::X86_64,
            8_000,
            32_768,
            102_400,
            None,
            0,
            112,
            1,
            true,
            true,
            360_000,
        ),
        MachineCatalogEntry::new(
            "Standard_E8s_v5".to_owned(),
            HostArch::X86_64,
            8_000,
            65_536,
            102_400,
            None,
            0,
            112,
            1,
            true,
            true,
            450_000,
        ),
    ]
}

pub(crate) fn gcp_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry::new(
        "n2-standard-8".to_owned(),
        HostArch::X86_64,
        8_000,
        32_768,
        102_400,
        None,
        0,
        110,
        1,
        true,
        true,
        340_000,
    )]
}

pub(crate) fn aws_catalog() -> Vec<MachineCatalogEntry> {
    vec![MachineCatalogEntry::new(
        "c7g.2xlarge".to_owned(),
        HostArch::Arm64,
        8_000,
        16_384,
        102_400,
        None,
        0,
        120,
        1,
        true,
        true,
        290_000,
    )]
}

pub(crate) fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

pub(crate) fn default_azure_config(auth: AzureAuthConfig) -> AzureSpotConfig {
    let mut cfg = AzureSpotConfig::new(
        "00000000-1111-2222-3333-444444444444",
        "rvisor-rg",
        "eastus",
        "prod-east",
        auth,
        azure_catalog(),
        generous_quota(),
    );
    cfg.pool_tag = Some("sandbox-spot".to_owned());
    cfg.worker_class_tag = Some("cpu-8c".to_owned());
    cfg.availability_zones = vec!["1".to_owned(), "2".to_owned()];
    cfg
}

#[derive(Clone)]
pub(crate) struct MockAzureTransport {
    recorded: Arc<Mutex<Vec<AzureHttpRequest>>>,
    replies: Arc<Mutex<VecDeque<AzureHttpResponse>>>,
}

impl MockAzureTransport {
    pub(crate) fn new(replies: Vec<AzureHttpResponse>) -> Self {
        Self {
            recorded: Arc::new(Mutex::new(Vec::new())),
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        }
    }

    pub(crate) fn recorded(&self) -> Vec<AzureHttpRequest> {
        self.recorded.lock().unwrap().clone()
    }
}

impl AzureHttpTransport for MockAzureTransport {
    fn send(&self, req: &AzureHttpRequest) -> Result<AzureHttpResponse, CloudError> {
        self.recorded.lock().unwrap().push(req.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CloudError::Internal("no queued mock Azure reply".to_owned()))
    }
}

pub(crate) fn json_resp(status: u16, body: impl Into<String>) -> AzureHttpResponse {
    AzureHttpResponse {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.into(),
    }
}

pub(crate) type RecordedGcpCall = (String, String, Option<String>);

#[derive(Clone)]
pub(crate) struct MockGcpTransport {
    recorded: Arc<Mutex<Vec<RecordedGcpCall>>>,
    replies: Arc<Mutex<VecDeque<GcpHttpResponse>>>,
}

impl MockGcpTransport {
    pub(crate) fn new(replies: Vec<GcpHttpResponse>) -> Self {
        Self {
            recorded: Arc::new(Mutex::new(Vec::new())),
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
        }
    }

    pub(crate) fn recorded(&self) -> Vec<RecordedGcpCall> {
        self.recorded.lock().unwrap().clone()
    }
}

impl GcpHttpTransport for MockGcpTransport {
    fn send_json(
        &self,
        method: &str,
        path: &str,
        _auth_bearer: &str,
        body: Option<&str>,
    ) -> Result<GcpHttpResponse, CloudError> {
        self.recorded.lock().unwrap().push((
            method.to_owned(),
            path.to_owned(),
            body.map(str::to_owned),
        ));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| CloudError::Internal("no queued mock GCP reply".to_owned()))
    }
}

/// Mock AWS driver that can fail launches with `InsufficientCapacity` while tracking pre-existing
/// or launched instances and recording `terminate_instances` calls.
pub(crate) struct MockAwsDriver {
    region: String,
    catalog: Vec<MachineCatalogEntry>,
    fail_launch: AtomicBool,
    instances: Mutex<Vec<CloudInstance>>,
    terminated: Arc<Mutex<Vec<String>>>,
}

impl MockAwsDriver {
    pub(crate) fn failing_capacity(region: &str, terminated: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            region: region.to_owned(),
            catalog: aws_catalog(),
            fail_launch: AtomicBool::new(true),
            instances: Mutex::new(Vec::new()),
            terminated,
        }
    }

    pub(crate) fn insert_instance(&self, inst: CloudInstance) {
        self.instances.lock().unwrap().push(inst);
    }
}

impl CloudDriver for MockAwsDriver {
    fn provider(&self) -> &str {
        "aws"
    }

    fn region(&self) -> &str {
        &self.region
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        Ok(self.instances.lock().unwrap().clone())
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        Ok(generous_quota())
    }

    fn launch_fleet(&self, _req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        if self.fail_launch.load(Ordering::SeqCst) {
            return Err(CloudError::InsufficientCapacity(
                "AWS EC2 InsufficientInstanceCapacity in us-east-1".to_owned(),
            ));
        }
        Ok(FleetLaunchResult::default())
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        self.terminated.lock().unwrap().extend(ids.iter().cloned());
        let mut guard = self.instances.lock().unwrap();
        let mut accepted = Vec::new();
        for id in ids {
            if let Some(pos) = guard.iter().position(|i| &i.instance_id == id) {
                guard.remove(pos);
                accepted.push(id.clone());
            }
        }
        Ok(accepted)
    }
}
