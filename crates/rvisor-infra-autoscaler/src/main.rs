#![forbid(unsafe_code)]

//! CLI entry point for `rvisor-infra-autoscaler`.

use std::collections::BTreeMap;
use std::env;

use rvisor_infra_autoscaler::{
    AutoscalerHost, AwsDriver, AwsDriverConfig, CloudDriver, FleetSignals, ScalePolicy,
    StaticDriver, TargetBandScalePolicy,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            print_usage();
        }
        Some("--version" | "-V") => {
            println!("rvisor-infra-autoscaler {}", env!("CARGO_PKG_VERSION"));
        }
        Some("--driver") => match args.get(1).map(String::as_str) {
            Some("static") => {
                let host =
                    AutoscalerHost::new(TargetBandScalePolicy::default(), StaticDriver::new());
                println!(
                    "rvisor-infra-autoscaler initialized (driver={}, policy={})",
                    host.driver().name(),
                    host.policy().name()
                );
            }
            Some("aws") => {
                let region = env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
                let az = env::var("RVISOR_AWS_AZ").unwrap_or_else(|_| format!("{region}a"));
                let vpc = env::var("RVISOR_AWS_VPC").unwrap_or_else(|_| "vpc-default".to_owned());
                let endpoint = env::var("RVISOR_AWS_EC2_ENDPOINT")
                    .unwrap_or_else(|_| "http://127.0.0.1:8080".to_owned());
                let mut cfg = AwsDriverConfig::new(region, az, vpc, endpoint);
                if let Ok(imds) = env::var("RVISOR_AWS_IMDS_ENDPOINT") {
                    cfg.imds_endpoint = Some(imds);
                }
                let mut host = AutoscalerHost::new(
                    TargetBandScalePolicy::default(),
                    AwsDriver::with_http_transport(cfg),
                );
                let _ =
                    host.reconcile_fleet(FleetSignals::new(0), &BTreeMap::new(), &BTreeMap::new());
                println!(
                    "rvisor-infra-autoscaler initialized (driver={}, policy={})",
                    host.driver().name(),
                    host.policy().name()
                );
            }
            other => {
                eprintln!(
                    "unknown driver `{}` (expected `static` or `aws`)",
                    other.unwrap_or("")
                );
                std::process::exit(2);
            }
        },
        None => {
            let host = AutoscalerHost::new(TargetBandScalePolicy::default(), StaticDriver::new());
            println!(
                "rvisor-infra-autoscaler ready (driver={}, policy={})",
                host.driver().name(),
                host.policy().name()
            );
        }
        Some(other) => {
            eprintln!("unknown argument `{other}` (run with --help)");
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    println!(
        "Usage: rvisor-infra-autoscaler [--driver static|aws] [--help] [--version]\n\n\
         Runs the rvisor fleet autoscaler, cloud driver, spot drain orchestrator, and rollout controller."
    );
}
