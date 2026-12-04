#![forbid(unsafe_code)]

//! Integration tests for `AzureSpotDriver` and 3-cloud (AWS + GCP + Azure) `BurstingCloudRouter`
//! failover (`Part of #687`).

mod harness;

mod azure_driver_ops;
mod azure_quotas_errors_and_http;
mod multicloud_bursting;
