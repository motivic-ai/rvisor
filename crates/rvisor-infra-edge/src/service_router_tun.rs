use std::fs::File;
use std::io::Read;
use std::net::{Ipv6Addr, SocketAddr};

use crate::api_client::{ApiClientConfig, decode_hex_array};
use crate::router::EdgeRouterConfig;

pub(super) struct ServiceRouterTun {
    pub ready_suffix: String,
    #[cfg(target_os = "linux")]
    _node: crate::tun_uplink::EdgeTunNode,
}

fn flag<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    for (i, arg) in args.iter().enumerate() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if flag == name {
            let value = inline.or_else(|| args.get(i + 1).map(String::as_str));
            return value
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .map(Some)
                .ok_or_else(|| format!("{name} requires a value"));
        }
    }
    Ok(None)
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

pub(super) fn start(
    args: &[String],
    client: Option<&ApiClientConfig>,
) -> Result<Option<ServiceRouterTun>, String> {
    let Some(name) = flag(args, "--tun")? else {
        for option in [
            "--tunnel-bind",
            "--tunnel-key-file",
            "--region",
            "--edge-ingress-addr",
        ] {
            if flag(args, option)?.is_some() {
                return Err(format!("{option} requires --tun"));
            }
        }
        return Ok(None);
    };
    let required = |option| flag(args, option)?.ok_or_else(|| format!("--tun requires {option}"));
    let client = client.ok_or("--tun requires --api")?;
    let bind: SocketAddr = required("--tunnel-bind")?
        .parse()
        .map_err(|e| format!("invalid --tunnel-bind: {e}"))?;
    if bind.ip().is_unspecified() {
        return Err("--tunnel-bind requires a specific IP address".into());
    }
    let addr: Ipv6Addr = required("--edge-ingress-addr")?
        .parse()
        .map_err(|e| format!("invalid --edge-ingress-addr: {e}"))?;
    let config = EdgeRouterConfig {
        local_region_id: required("--region")?
            .parse()
            .map_err(|e| format!("invalid --region: {e}"))?,
        edge_ingress_addr: Some(addr),
        intra_region_key: Some(read_key(required("--tunnel-key-file")?)?),
        ..EdgeRouterConfig::default()
    };
    config
        .validate()
        .map_err(|e| format!("invalid --edge-ingress-addr: {e}"))?;
    if client.bearer_token.is_none() && client.signer_token.is_none() {
        return Err(
            "--tun requires an API credential (--router-token, --api-token or --api-token-file): \
             the locations route answers nothing without one"
                .into(),
        );
    }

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
        Ok(Some(ServiceRouterTun {
            ready_suffix: format!(" tun={} tunnel={}", node.tun_name(), node.tunnel_addr()),
            _node: node,
        }))
    }
}
