#![forbid(unsafe_code)]

//! Single-bundle CLI parsing and personality dispatch for `rvisor-worker`.

mod config;
mod parse;
pub mod toml_config;

#[cfg(test)]
mod tests;

use std::env;
use std::path::Path;

pub use config::{VividConfig, WorkerConfig, WorkerTlsConfig};
pub use parse::parse_args;
pub use toml_config::{WorkerTomlConfig, load_worker_toml, parse_worker_toml};

/// Execution personalities bundled inside the single static `rvisor-worker` binary.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Personality {
    Worker,
    Pager,
    Switch,
    Gpuio,
    Data,
    Bare,
    ImageBuild,
}

impl Personality {
    /// Parse a `--personality` flag value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "worker" => Some(Self::Worker),
            "pager" => Some(Self::Pager),
            "switch" => Some(Self::Switch),
            "gpuio" => Some(Self::Gpuio),
            "data" => Some(Self::Data),
            "bare" => Some(Self::Bare),
            "image-build" => Some(Self::ImageBuild),
            _ => None,
        }
    }

    /// Infer the default personality from `argv[0]`'s file basename.
    pub fn from_argv0(arg0: &str) -> Self {
        let basename = Path::new(arg0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(arg0);
        match basename {
            "rvisor-worker-pager" | "pager" => Self::Pager,
            "rvisor-worker-switch" | "switch" => Self::Switch,
            "rvisor-warden-gpuio" | "gpuio" => Self::Gpuio,
            "rvisor-worker-data" | "data" => Self::Data,
            _ => Self::Worker,
        }
    }

    /// Canonical personality name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Pager => "pager",
            Self::Switch => "switch",
            Self::Gpuio => "gpuio",
            Self::Data => "data",
            Self::Bare => "bare",
            Self::ImageBuild => "image-build",
        }
    }

    /// Usage string printed on `--help`.
    pub const fn usage(self) -> &'static str {
        match self {
            Self::Worker => {
                "Usage: rvisor-worker [--personality <worker|pager|switch|gpuio|data|bare|image-build>] [OPTIONS]\n\n\
                 Per-machine worker bundle supervisor.\n\n\
                 Required options (worker personality):\n\
                   --control-plane <host:port>   Control-plane endpoint to join\n\
                   --listen <host:port>          Local TCP address to bind (supports 127.0.0.1:0)\n\
                   --blob-dir <dir>              Local content-addressed blob directory\n\
                   --journal-dir <dir>           Restart-surviving worker journal directory\n\n\
                 Optional options:\n\
                   --config <path>               Load worker defaults from a TOML file (e.g. /etc/rvisor/worker.toml); CLI flags override\n\
                   --drain-sock <path>           Local admin Unix socket (mode 0600) for runtime drain/uncordon commands\n\
                   --warden-bin <path>           Path to rvisor-warden binary (default: sibling rvisor-warden)\n\
                   --identity <name>             Worker identity reported on join (default: local hostname)\n\
                   --reclaimable                 Mark host as reclaimable (spot) capacity\n\
                   --reclaim-notice-ms <ms>      Reclaim warning budget in milliseconds (default: 0)\n\
                   --addr-file <path>            Write bound --listen address atomically to file\n\
                   --region <name>               Region name (used for SPIFFE mTLS verification when --tls-region is omitted)\n\
                   --region-id <u16>             Numeric region identifier reported in telemetry (default: 0)\n\
                   --az-id <u16>                 Availability-zone identifier reported in telemetry (default: 0)\n\
                   --vpc-id <u32>                VPC identifier reported in telemetry (default: 0)\n\
                   --imds-endpoint <url>         Optional IMDSv2 HTTP endpoint (e.g. http://169.254.169.254:80)\n\
                   --imds-poll-interval-ms <ms>  IMDSv2 poll interval in milliseconds (default: 5000)\n\
                   --warden-pool-size <n>        Pre-started idle warden pool size (default: 0)\n\
                   --exposure-reserve-ms <ms>    Safety reserve subtracted from reclaim notice budget\n\
                   --initial-drain-rate-bps <n>  Initial EWMA drain-rate seed in bytes/sec\n\
                   --pass-interval-ms <ms>       Optional background pass snapshot interval (0 = disabled)\n\
                   --inherit-warden-stdout       Forward guest console output to the worker's stdout\n\
                   --peer-key-file <path>        Key shared with the API that authenticates console requests\n\
                   --cgroup-root <path>          Writable cgroup v2 directory for per-job limits and kill\n\
                   --pager-admin-socket <path>     Worker-only pager admin Unix socket for job registration\n\
                   --pager-socket <path>         Pager sandbox Unix socket forwarded to spawned rvisor-warden processes\n\
                   --data-socket <path>          Forward sandbox /run/rvisor/data to rvisor-infra-data Unix socket\n\
                   --data-worker-socket <path>   Connect sandbox /run/rvisor/data to local worker-data relay socket\n\
                   --data-namespace-prefix <str> Per-tenant --data-namespace prefix (default: tenant)\n\
                   --gpu-scrub-command <path>   Run <path> <card UUID> to scrub and health-check a whole card\n\
                   --gpu-scrub-timeout-ms <n>   Scrub command timeout in milliseconds (default: 60000)\n\
                   --gpu-broker-cgroup-parent <dir> Parent cgroup v2 dir for confined gpuio brokers\n\
                   --gpu-broker-uid <uid>        Non-root UID for confined gpuio broker processes\n\
                   --gpu-broker-gid <gid>        Non-root GID for confined gpuio broker processes\n\
                   --nvidia-driver-layer <dir>   Host-matching NVIDIA userspace driver layer directory\n\
                   --vivid-monitor-bin <path>    Monitor binary for jobs of the vivid runtime (without it they are refused)\n\
                   --vivid-cache-dir <dir>       Directory of shared Vivid image lowers (requires --vivid-monitor-bin)\n\
                   --vivid-initrd <path>         Runtime cpio for Vivid image jobs (requires --vivid-monitor-bin)\n\
                   --vivid-upper-mib <n>         Private upper size in MiB (default 1024; requires --vivid-monitor-bin)\n\
                   --vivid-monitor-arg <arg>     Argument passed to every monitor (repeatable; requires --vivid-monitor-bin)\n\
                   --net                         Give every sandbox an eth0 on this worker's virtual switch\n\
                   --net-tenant <u64>            Tenant of sandboxes whose spawn names none (default: 0)\n\
                   --net-egress-block <ip:port:n> Egress port block for one sandbox (repeat for a pool)\n\
                   --net-tunnel-bind <ip:port>   UDP address for cross-host switch tunnel traffic (default: 127.0.0.1:0)\n\
                   --net-edge <ip:port>          Trusted regional edge tunnel address (repeatable, requires --net).\n\
                                                 On a reply cache miss, the worker attempts the first entry as given. Match the sender as the socket reports it\n\
                                                 ([::ffff:a.b.c.d]:port for IPv4 on dual-stack IPv6). With the wrong form, ingress is dropped or never arrives,\n\
                                                 and the reply may fail or arrive. Authenticated, decoded edge-ingress data from an unlisted sender is dropped\n\
                                                 and counted as unlisted. A bad MAC counts as an authentication failure from any sender. Unreceived datagrams count nowhere.\n\
                                                 Startup rejects missing or malformed entries, port 0, duplicates, and unspecified, multicast or limited broadcast\n\
                                                 (255.255.255.255) addresses, including IPv4-mapped forms. Subnet-directed broadcasts cannot be identified and are accepted.\n\
                                                 Link-local IPv6 requires a nonzero numeric zone. All other addresses require a zero or absent zone.\n\
                                                 The worker rejects its own tunnel address, including the equivalent IPv4-mapped or plain IPv4 form.\n\
                                                 When regional edges change, update the flags and restart every worker.\n\
                   --api-addr <ip:port>          Control-plane API address for sandbox location and alias lookups (alias: --net-api; requires --net)\n\
                   --api-key-file <path>         Bearer token file for --api-addr (alias: --net-api-key-file; requires --api-addr)\n\
                   --egress-uplink <none|host>   Internet egress uplink mode (default: none; requires --net)\n\
                   --egress-uplink-allow <cidr>  CIDR permitted by host uplink (repeatable; requires --egress-uplink host)\n\
                   --egress-uplink-deny <cidr>   CIDR denied by host uplink (repeatable; requires --egress-uplink host)\n\
                   --egress-proxy-admin-socket <path> Switch-hosted egress proxy admin Unix socket for Option B secrets\n\
                   --egress-proxy-gateway-addr <ip:port> Sandbox-visible gateway ip:port for egress proxy (requires --egress-proxy-admin-socket)\n\
                   --secrets-seal-key-file <path> 32-byte hex key file used to unseal SpawnItem::sealed_secrets\n\
                   --tls-cert <pem>              PEM leaf (+ intermediate) X.509-SVID certificate chain\n\
                   --tls-key <pem>               PEM PKCS#8 Ed25519 private key matching --tls-cert\n\
                   --tls-trust-bundle <pem>      PEM SPIFFE trust-anchor bundle\n\
                   --tls-trust-domain <domain>   SPIFFE trust domain (e.g. rvisor.internal)\n\
                   --tls-region <region>         Expected SPIFFE region for this worker and mesh peers\n\
                   --svid-renew-url <url>        Optional HTTPS mTLS endpoint for background SVID renewal (POST /v1/renew)\n\
                   --upgrade-handover-socket <path> Unix domain socket path for side-by-side live worker handover\n\
                   -V, --version                 Print version and exit\n\
                   -h, --help                    Print this help message and exit\n"
            }
            Self::Pager => {
                "Usage: rvisor-worker-pager [OPTIONS]\n\
                   or: rvisor-worker --personality pager [OPTIONS]\n\n\
                 Per-machine blob cache daemon and shared-volume call relay.\n\
                 Run with --help for full pager daemon options.\n"
            }
            Self::Switch => {
                "Usage: rvisor-worker-switch [OPTIONS]\n\
                   or: rvisor-worker --personality switch [OPTIONS]\n\n\
                 Per-machine virtual switch, tunneling, egress rules, and name resolution.\n\
                 Run with --help for full switch daemon options.\n"
            }
            Self::Gpuio => {
                "Usage: rvisor-warden-gpuio [OPTIONS]\n\
                   or: rvisor-worker --personality gpuio [OPTIONS]\n\n\
                 Per-sandbox GPU device broker holding device descriptors across warden upgrades.\n\
                 Run with --help for full gpuio broker options.\n"
            }
            Self::Data => {
                "Usage: rvisor-worker-data [OPTIONS]\n\
                   or: rvisor-worker --personality data [OPTIONS]\n\n\
                 Per-machine data relay and shared-memory fast path for rings and queues.\n\
                 Run with --help for full data relay options.\n"
            }
            Self::Bare => {
                "Usage: rvisor-worker --personality bare --control-socket <path> --blob-dir <dir> \
                 --exit-journal <path> --job-dir <dir>\n\n\
                 Started by the worker for one bare job: runs the job's executable with no \
                 warden, kills it when the lease runs out, and speaks the warden control protocol.\n"
            }
            Self::ImageBuild => {
                "Usage: rvisor-worker --personality image-build --control-socket <path> --blob-dir <dir> \
                 --exit-journal <path> --job-dir <dir> [--build-cache-dir <dir>] [--registry-dir <dir>] \
                 [--tenant-id <u64>]\n\n\
                 Started by the worker for one image build job: executes the build spec against \
                 the shared blob store, persists the receipt id, and speaks the warden control protocol.\n"
            }
        }
    }
}

/// Top-level action decided from command-line arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum CliAction {
    Help(Personality),
    Version,
    RunPersonality {
        personality: Personality,
        args: Vec<String>,
    },
    RunWorker(WorkerConfig),
}

/// Process entrypoint invoked by `src/main.rs`. Returns the exit status code.
pub fn main_entry() -> i32 {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "rvisor-worker".to_owned());
    match parse_args(&argv0, args) {
        Ok(CliAction::Help(personality)) => {
            print!("{}", personality.usage());
            0
        }
        Ok(CliAction::Version) => {
            println!(
                "{}",
                rvisor_common::cli::format_version(
                    "rvisor-worker",
                    rvisor_protocol::BINARY_VERSION_TAG,
                )
            );
            0
        }
        Ok(CliAction::RunPersonality { personality, args }) => match personality {
            Personality::Pager => match rvisor_worker_pager::run_pager_main(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-pager: {err}");
                    1
                }
            },
            Personality::Switch => match rvisor_worker_switch::run_cli(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-switch: {err}");
                    1
                }
            },
            Personality::Gpuio => rvisor_warden_gpuio::run_broker_cli(&args),
            Personality::Data => match rvisor_worker_data::run_data_relay_main(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-data: {err}");
                    1
                }
            },
            Personality::Bare => crate::bare::run_bare_main(&args),
            Personality::ImageBuild => crate::bare::run_image_build_main(&args),
            Personality::Worker => unreachable!("RunPersonality is only produced for non-worker"),
        },
        Ok(CliAction::RunWorker(config)) => match crate::worker::run(config) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("rvisor-worker: error: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("rvisor-worker: {err}");
            2
        }
    }
}
