use rvisor_infra_autoscaler::fleet_cloud::{CloudQuota, MachineCatalogEntry, QuotaLimit};
use rvisor_infra_autoscaler::fleet_core::LeaseToken;
use rvisor_protocol::HostArch;
use std::collections::BTreeMap;

pub(crate) fn sample_catalog() -> Vec<MachineCatalogEntry> {
    vec![
        MachineCatalogEntry::new(
            "c7g.4xlarge".to_owned(),
            HostArch::Arm64,
            16_000,
            32_768,
            204_800,
            None,
            0,
            120,
            1,
            true,
            true,
            580_000,
        ),
        MachineCatalogEntry::new(
            "m7g.4xlarge".to_owned(),
            HostArch::Arm64,
            16_000,
            65_536,
            204_800,
            None,
            0,
            115,
            1,
            true,
            true,
            650_000,
        ),
        MachineCatalogEntry::new(
            "g5.2xlarge".to_owned(),
            HostArch::X86_64,
            8_000,
            32_768,
            450_000,
            Some("nvidia-a10g".to_owned()),
            1,
            100,
            1,
            true,
            true,
            1_212_000,
        ),
    ]
}

pub(crate) fn generous_quota() -> CloudQuota {
    CloudQuota {
        on_demand: QuotaLimit::new(256, 32),
        spot: QuotaLimit::new(256, 32),
        per_family_on_demand: BTreeMap::new(),
        per_family_spot: BTreeMap::new(),
    }
}

pub(crate) fn valid_lease(owner: &str, fencing_token: u64, expires_at_unix_ms: u64) -> LeaseToken {
    LeaseToken {
        owner_id: owner.to_owned(),
        region: "us-east-1".to_owned(),
        fencing_token,
        expires_at_unix_ms,
    }
}
