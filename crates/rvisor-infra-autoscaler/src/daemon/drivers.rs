//! Multi-cloud fleet driver construction for the autoscaler daemon.

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use rvisor_protocol::HostArch;

use super::cli::{AutoscalerCliConfig, DriverCliOptions, DriverKind};
use crate::azure_spot::{AzureAuthConfig, AzureSpotConfig, AzureSpotDriver};
use crate::bursting::{BurstTierConfig, BurstTierKind, BurstingCloudRouter, BurstingPolicy};
use crate::ec2_fleet::{AwsCredentials, AwsEc2FleetDriver, Ec2FleetConfig};
use crate::error::AutoscalerError;
use crate::fleet_cloud::{
    Clock, CloudDriver as FleetCloudDriver, CloudError, CloudInstance as FleetCloudInstance,
    CloudQuota, FleetLaunchRequest, FleetLaunchResult, MachineCatalogEntry, QuotaLimit,
    SimulatedCloudDriver,
};
use crate::gcp_spot::{GcpCredentials, GcpSpotConfig, GcpSpotDriver};

pub(crate) struct BoxedFleetDriver(pub(crate) Box<dyn FleetCloudDriver>);

impl FleetCloudDriver for BoxedFleetDriver {
    fn provider(&self) -> &str {
        self.0.provider()
    }

    fn region(&self) -> &str {
        self.0.region()
    }

    fn list_instances(&self) -> Result<Vec<FleetCloudInstance>, CloudError> {
        self.0.list_instances()
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        self.0.catalog()
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        self.0.quotas()
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        self.0.launch_fleet(req)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        self.0.terminate_instances(ids)
    }
}

pub(crate) fn default_machine_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry::new(
            "c7g.4xlarge",
            HostArch::Arm64,
            16_000,
            32_768,
            100_000,
            None,
            0,
            100,
            1,
            true,
            true,
            580_000,
        ),
        MachineCatalogEntry::new(
            "c7i.4xlarge",
            HostArch::X86_64,
            16_000,
            32_768,
            100_000,
            None,
            0,
            100,
            1,
            true,
            true,
            680_000,
        ),
    ]
}

pub(crate) fn default_cloud_quotas() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(512, 64),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

fn non_empty_env(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn cli_or_env(cli: &Option<String>, env_keys: &[&str]) -> Option<String> {
    cli.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env(env_keys))
}

fn cluster_tag(opts: &DriverCliOptions) -> String {
    cli_or_env(&opts.cluster_tag, &["RVISOR_CLUSTER_TAG"]).unwrap_or_else(|| "rvisor".to_owned())
}

fn build_aws_fleet_driver(
    region: &str,
    opts: &DriverCliOptions,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let creds = AwsCredentials::from_env().map_err(|e| {
        AutoscalerError::InvalidInput(format!("aws-fleet driver credentials error: {e}"))
    })?;
    let launch_template_id = cli_or_env(
        &opts.aws_launch_template_id,
        &["RVISOR_AWS_LAUNCH_TEMPLATE_ID"],
    )
    .ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "aws-fleet driver requires --aws-launch-template-id (or RVISOR_AWS_LAUNCH_TEMPLATE_ID)"
                .to_owned(),
        )
    })?;
    let mut cfg = Ec2FleetConfig::new(
        region.to_owned(),
        cluster_tag(opts),
        launch_template_id,
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(version) = cli_or_env(
        &opts.aws_launch_template_version,
        &["RVISOR_AWS_LAUNCH_TEMPLATE_VERSION"],
    ) {
        cfg.launch_template_version = version;
    }
    if !opts.aws_subnet_ids.is_empty() {
        cfg.subnet_ids = opts.aws_subnet_ids.clone();
    } else if let Some(subnets) = non_empty_env(&["RVISOR_AWS_SUBNET_IDS"]) {
        cfg.subnet_ids = subnets
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if let Some(endpoint) = non_empty_env(&["RVISOR_AWS_EC2_ENDPOINT"]) {
        cfg.endpoint_url = Some(endpoint);
    }
    Ok(Box::new(AwsEc2FleetDriver::new(cfg, creds, clock)))
}

fn build_gcp_driver(
    _region: &str,
    opts: &DriverCliOptions,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let project_id = cli_or_env(
        &opts.gcp_project_id,
        &["RVISOR_GCP_PROJECT_ID", "GCP_PROJECT_ID"],
    )
    .ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "gcp driver requires --gcp-project-id (or RVISOR_GCP_PROJECT_ID / GCP_PROJECT_ID)"
                .to_owned(),
        )
    })?;
    let zone = cli_or_env(&opts.gcp_zone, &["RVISOR_GCP_ZONE", "GCP_ZONE"]).ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "gcp driver requires --gcp-zone (or RVISOR_GCP_ZONE / GCP_ZONE)".to_owned(),
        )
    })?;
    let access_token = non_empty_env(&["RVISOR_GCP_ACCESS_TOKEN", "GCP_ACCESS_TOKEN"])
        .ok_or_else(|| {
            AutoscalerError::InvalidInput(
                "gcp driver requires RVISOR_GCP_ACCESS_TOKEN (or GCP_ACCESS_TOKEN) environment variable"
                    .to_owned(),
            )
        })?;
    let mut cfg = GcpSpotConfig::new(
        project_id.clone(),
        zone.clone(),
        cluster_tag(opts),
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(endpoint) = non_empty_env(&["RVISOR_GCP_ENDPOINT"]) {
        cfg.endpoint_url = Some(endpoint);
    }
    if let Some(template) = cli_or_env(
        &opts.gcp_instance_template,
        &["RVISOR_GCP_INSTANCE_TEMPLATE"],
    ) {
        cfg.source_instance_template = Some(template);
    }
    let creds = GcpCredentials::new(project_id, zone, access_token);
    Ok(Box::new(GcpSpotDriver::new(cfg, creds, clock)))
}

fn build_azure_driver(
    region: &str,
    opts: &DriverCliOptions,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let subscription_id = cli_or_env(
        &opts.azure_subscription_id,
        &["RVISOR_AZURE_SUBSCRIPTION_ID", "AZURE_SUBSCRIPTION_ID"],
    )
    .ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "azure driver requires --azure-subscription-id (or RVISOR_AZURE_SUBSCRIPTION_ID / AZURE_SUBSCRIPTION_ID)"
                .to_owned(),
        )
    })?;
    let resource_group = cli_or_env(
        &opts.azure_resource_group,
        &["RVISOR_AZURE_RESOURCE_GROUP", "AZURE_RESOURCE_GROUP"],
    )
    .ok_or_else(|| {
        AutoscalerError::InvalidInput(
            "azure driver requires --azure-resource-group (or RVISOR_AZURE_RESOURCE_GROUP / AZURE_RESOURCE_GROUP)"
                .to_owned(),
        )
    })?;

    let use_managed_identity = opts.azure_managed_identity
        || non_empty_env(&["RVISOR_AZURE_USE_MANAGED_IDENTITY"])
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let auth = if let Some(tok) =
        non_empty_env(&["RVISOR_AZURE_ACCESS_TOKEN", "AZURE_ACCESS_TOKEN"])
    {
        AzureAuthConfig::static_bearer(tok)
    } else if use_managed_identity {
        if let Some(client_id) = cli_or_env(&opts.azure_client_id, &["RVISOR_AZURE_CLIENT_ID"]) {
            AzureAuthConfig::user_assigned_managed_identity(client_id)
        } else {
            AzureAuthConfig::managed_identity()
        }
    } else {
        return Err(AutoscalerError::InvalidInput(
            "azure driver requires RVISOR_AZURE_ACCESS_TOKEN (or AZURE_ACCESS_TOKEN) or --azure-managed-identity"
                .to_owned(),
        ));
    };

    let mut cfg = AzureSpotConfig::new(
        subscription_id,
        resource_group,
        region.to_owned(),
        cluster_tag(opts),
        auth,
        default_machine_catalog(),
        default_cloud_quotas(),
    );
    if let Some(endpoint) = non_empty_env(&["RVISOR_AZURE_API_ENDPOINT"]) {
        cfg.api_endpoint = endpoint;
    }
    if let Some(subnet) = cli_or_env(&opts.azure_subnet_id, &["RVISOR_AZURE_SUBNET_ID"]) {
        cfg.subnet_id = Some(subnet);
    }
    if let Some(image) = cli_or_env(&opts.azure_image_id, &["RVISOR_AZURE_IMAGE_ID"]) {
        cfg.image_id = Some(image);
    }
    Ok(Box::new(AzureSpotDriver::new(cfg, clock)))
}

fn build_burst_driver(
    region: &str,
    opts: &DriverCliOptions,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn FleetCloudDriver>, AutoscalerError> {
    let tier_names: Vec<String> = if !opts.burst_tiers.is_empty() {
        opts.burst_tiers.clone()
    } else if let Some(raw_tiers) = non_empty_env(&["RVISOR_BURST_TIERS"]) {
        raw_tiers
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        return Err(AutoscalerError::InvalidInput(
            "burst driver requires --burst-tiers (or RVISOR_BURST_TIERS): comma-separated list of sim|aws-fleet|gcp|azure"
                .to_owned(),
        ));
    };

    let mut tiers = Vec::new();
    for (idx, name) in tier_names.iter().enumerate() {
        let (kind, unit_cost_cents_per_hr, driver): (
            BurstTierKind,
            u32,
            Box<dyn FleetCloudDriver>,
        ) = match name.as_str() {
            "sim" | "simulated" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                50 + (idx as u32) * 10,
                Box::new(SimulatedCloudDriver::new(
                    region.to_owned(),
                    default_machine_catalog(),
                    default_cloud_quotas(),
                    Arc::clone(&clock),
                )),
            ),
            "aws-fleet" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                58,
                build_aws_fleet_driver(region, opts, Arc::clone(&clock))?,
            ),
            "gcp" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                62,
                build_gcp_driver(region, opts, Arc::clone(&clock))?,
            ),
            "azure" => (
                if idx == 0 {
                    BurstTierKind::PrimaryCloudSpot
                } else {
                    BurstTierKind::BurstCloudSpot
                },
                65,
                build_azure_driver(region, opts, Arc::clone(&clock))?,
            ),
            other => {
                return Err(AutoscalerError::InvalidInput(format!(
                    "unknown burst tier `{other}` (expected sim|aws-fleet|gcp|azure)"
                )));
            }
        };
        tiers.push(BurstTierConfig {
            name: format!("{name}-{idx}"),
            kind,
            allow_sensitive: false,
            unit_cost_cents_per_hr,
            priority: idx as u32,
            driver,
        });
    }

    if tiers.is_empty() {
        return Err(AutoscalerError::InvalidInput(
            "--burst-tiers must contain at least one tier".to_owned(),
        ));
    }

    Ok(Box::new(BurstingCloudRouter::new(
        region.to_owned(),
        tiers,
        BurstingPolicy::default(),
        clock,
    )))
}

pub(crate) fn build_fleet_driver(
    config: &AutoscalerCliConfig,
    clock: Arc<dyn Clock>,
) -> Result<BoxedFleetDriver, AutoscalerError> {
    match config.driver {
        DriverKind::Static => Ok(BoxedFleetDriver(Box::new(SimulatedCloudDriver::new(
            config.region.clone(),
            Vec::new(),
            CloudQuota::default(),
            clock,
        )))),
        DriverKind::Sim => Ok(BoxedFleetDriver(Box::new(SimulatedCloudDriver::new(
            config.region.clone(),
            default_machine_catalog(),
            default_cloud_quotas(),
            clock,
        )))),
        DriverKind::AwsFleet => Ok(BoxedFleetDriver(build_aws_fleet_driver(
            &config.region,
            &config.driver_opts,
            clock,
        )?)),
        DriverKind::Gcp => Ok(BoxedFleetDriver(build_gcp_driver(
            &config.region,
            &config.driver_opts,
            clock,
        )?)),
        DriverKind::Azure => Ok(BoxedFleetDriver(build_azure_driver(
            &config.region,
            &config.driver_opts,
            clock,
        )?)),
        DriverKind::Burst => Ok(BoxedFleetDriver(build_burst_driver(
            &config.region,
            &config.driver_opts,
            clock,
        )?)),
    }
}
