//! Unified multi-cloud metadata poller enum dispatching across AWS, GCP, and Azure.

use super::{
    AwsImdsV2Adapter, AzureMetadataConfig, AzureScheduledEventsAdapter, CloudMetadataAdapter,
    GcpMetadataAdapter, GcpMetadataConfig, ImdsConfig, ImdsError, ImdsPollOutcome,
    MetadataProviderKind,
};

pub enum MultiCloudMetadataPoller {
    Aws(AwsImdsV2Adapter),
    Gcp(GcpMetadataAdapter),
    Azure(AzureScheduledEventsAdapter),
}

impl MultiCloudMetadataPoller {
    pub fn aws(config: ImdsConfig) -> Self {
        Self::Aws(AwsImdsV2Adapter::new(config))
    }

    pub fn gcp(config: GcpMetadataConfig) -> Self {
        Self::Gcp(GcpMetadataAdapter::new(config))
    }

    pub fn azure(config: AzureMetadataConfig) -> Self {
        Self::Azure(AzureScheduledEventsAdapter::new(config))
    }
}

impl CloudMetadataAdapter for MultiCloudMetadataPoller {
    fn provider(&self) -> MetadataProviderKind {
        match self {
            Self::Aws(adapter) => adapter.provider(),
            Self::Gcp(adapter) => adapter.provider(),
            Self::Azure(adapter) => adapter.provider(),
        }
    }

    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError> {
        match self {
            Self::Aws(adapter) => adapter.poll_once(now_unix_ms),
            Self::Gcp(adapter) => adapter.poll_once(now_unix_ms),
            Self::Azure(adapter) => adapter.poll_once(now_unix_ms),
        }
    }
}
