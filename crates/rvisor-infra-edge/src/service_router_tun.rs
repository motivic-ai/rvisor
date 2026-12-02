use std::fs::File;
use std::io::Read;
use std::net::{Ipv6Addr, SocketAddr};

use crate::api_client::{ApiClientConfig, decode_hex_array};
use crate::router::EdgeRouterConfig;

pub(super) struct ServiceRouterTun {
    pub ready_suffix: String,
    #[cfg(target_os = "linux")]
    pub(super) node: crate::tun_uplink::EdgeTunNode,
}

const CREDENTIAL_ERROR: &str = "--tun requires a well-formed API credential from --router-token or --api-token or --api-token-file";

pub(super) struct TunOptions<'a> {
    name: &'a str,
    bind: &'a str,
    key_file: &'a str,
    region: &'a str,
    ingress_addr: &'a str,
}

impl<'a> TunOptions<'a> {
    pub(super) fn parse(args: &'a [String]) -> Result<Option<Self>, String> {
        let mut name = None;
        let mut bind = None;
        let mut key_file = None;
        let mut region = None;
        let mut ingress_addr = None;
        let mut first_tun_flag = None;
        let mut words = args.iter().map(String::as_str);
        while let Some(word) = words.next() {
            let (flag, inline) = word
                .split_once('=')
                .map_or((word, None), |(k, v)| (k, Some(v)));
            let slot = match flag {
                "--tun" => &mut name,
                "--tunnel-bind" => &mut bind,
                "--tunnel-key-file" => &mut key_file,
                "--region" => &mut region,
                "--edge-ingress-addr" => &mut ingress_addr,
                "--api"
                | "--api-token"
                | "--api-token-file"
                | "--auth-poll-ms"
                | "--backend"
                | "--bearer-token"
                | "--cold-start-timeout-ms"
                | "--drain-timeout-ms"
                | "--hash-cookie"
                | "--hash-header"
                | "--host-cache-ttl-ms"
                | "--known-host"
                | "--listen"
                | "--load-bound-pct"
                | "--load-report-ms"
                | "--load-ttl-ms"
                | "--policy"
                | "--router-token"
                | "--run-ms"
                | "--service-domain"
                | "--service-id"
                | "--tenant-id"
                | "--tls-cert"
                | "--tls-custom-cert"
                | "--wakeup-token"
                | "--worker-threads" => {
                    if inline.is_none() {
                        let value = words.next();
                        if matches!(flag, "--router-token" | "--api-token")
                            && value == Some("--tun")
                        {
                            return Err(CREDENTIAL_ERROR.into());
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            let value = inline.or_else(|| words.next());
            if slot.is_none() {
                *slot = Some(
                    value
                        .filter(|v| !v.is_empty() && !v.starts_with("--"))
                        .ok_or_else(|| format!("{flag} requires a value"))?,
                );
            }
            first_tun_flag.get_or_insert(flag);
        }
        if let Some(name) = name {
            Ok(Some(Self {
                name,
                bind: bind.ok_or("--tun requires --tunnel-bind")?,
                key_file: key_file.ok_or("--tun requires --tunnel-key-file")?,
                region: region.ok_or("--tun requires --region")?,
                ingress_addr: ingress_addr.ok_or("--tun requires --edge-ingress-addr")?,
            }))
        } else if let Some(flag) = first_tun_flag {
            Err(format!("{flag} requires --tun"))
        } else {
            Ok(None)
        }
    }

    pub(super) fn start(
        self,
        client: Option<&ApiClientConfig>,
    ) -> Result<ServiceRouterTun, String> {
        let name = self.name;
        let client = client.ok_or("--tun requires --api")?;
        let credential = client
            .bearer_token
            .as_deref()
            .or(client.signer_token.as_deref());
        if !credential.is_some_and(|token| {
            !token.is_empty()
                && !token.starts_with("--")
                && !token.chars().any(|c| c.is_whitespace() || c.is_control())
        }) {
            return Err(CREDENTIAL_ERROR.into());
        }

        let bind: SocketAddr = self
            .bind
            .parse()
            .map_err(|e| format!("invalid --tunnel-bind: {e}"))?;
        if bind.ip().is_unspecified() {
            return Err("--tunnel-bind requires a specific IP address".into());
        }
        let addr: Ipv6Addr = self
            .ingress_addr
            .parse()
            .map_err(|e| format!("invalid --edge-ingress-addr: {e}"))?;
        let config = EdgeRouterConfig {
            local_region_id: self
                .region
                .parse()
                .map_err(|e| format!("invalid --region: {e}"))?,
            edge_ingress_addr: Some(addr),
            intra_region_key: Some(read_key(self.key_file)?),
            ..EdgeRouterConfig::default()
        };
        config
            .validate()
            .map_err(|e| format!("invalid --edge-ingress-addr: {e}"))?;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (client, name);
            Err("--tun requires Linux".into())
        }
        #[cfg(target_os = "linux")]
        {
            use crate::location_directory::ApiLocationDirectory;
            use crate::router::{EdgeRouter, InMemoryDirectory};
            use crate::tun_uplink::{EdgeTunConfig, EdgeTunNode};
            use std::sync::Arc;
            use tappers::{AddAddressV6, DeviceState, Interface, linux::Tun};

            let locations = ApiLocationDirectory::new(client.clone(), Default::default())
                .map_err(|e| format!("start --api location directory for --tun: {e}"))?;
            let directory = Arc::new(InMemoryDirectory::new(
                config.port_block_start,
                config.port_block_size,
            ));
            let router = EdgeRouter::new(
                config,
                directory.clone(),
                directory.clone(),
                Arc::new(locations),
            );
            let tun_config = EdgeTunConfig {
                tunnel_bind: bind,
                outbound_port_block_lookup: Some(directory.clone()),
                outbound_dedicated_ip_lookup: Some(directory),
                ..EdgeTunConfig::loopback_ephemeral()
            };
            let tun = Interface::new(name)
                .and_then(Tun::create_named)
                .map_err(|e| format!("create --tun device: {e}"))?;
            tun.set_mtu(tun_config.mtu)
                .and_then(|()| tun.set_state(DeviceState::Up))
                .map_err(|e| format!("configure --tun device: {e}"))?;
            let mut address = AddAddressV6::new(addr);
            address.set_netmask(128);
            tun.add_addr(address)
                .map_err(|e| format!("assign --edge-ingress-addr: {e}"))?;
            let node = EdgeTunNode::spawn_with_tun(router, tun, tun_config)
                .map_err(|e| format!("start --tun node: {e}"))?;
            Ok(ServiceRouterTun {
                ready_suffix: format!(" tun={} tunnel={}", node.tun_name(), node.tunnel_addr()),
                node,
            })
        }
    }
}

fn read_key(path: &str) -> Result<[u8; 32], String> {
    let mut raw = Vec::with_capacity(66);
    File::open(path)
        .and_then(|file| file.take(66).read_to_end(&mut raw))
        .map_err(|e| format!("cannot read --tunnel-key-file: {e}"))?;
    let hex = raw.strip_suffix(b"\n").unwrap_or(&raw);
    let key = std::str::from_utf8(hex)
        .ok()
        .and_then(decode_hex_array)
        .ok_or(
            "invalid --tunnel-key-file: expected 64 hexadecimal characters and an optional newline",
        )?;
    if key == [0; 32] {
        return Err("--tunnel-key-file must not be all zeros".into());
    }
    Ok(key)
}
