use rvisor_sdk::{
    CreateJobGroupRequest, CreateSandboxRequest, GpuAffinitySpec, GpuInterconnectTier,
    GroupFateSharing, GroupLocality, GroupPlacementMode, JobGroupInfo, ResourceRange,
    SchedulingConstraints, format_worker_id, parse_job_tier, parse_request_id, validate_group_id,
    validate_regions,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u32, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;
use super::sandbox::{parse_gpu_spec, parse_regions_csv, parse_vcpus_millis};

pub(crate) fn cmd_group(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("group");
        return Ok(EXIT_USAGE);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("group");
            Ok(EXIT_OK)
        }
        "create" => cmd_group_create(global, rest),
        "get" | "inspect" => cmd_group_get(global, rest),
        "ls" | "list" => cmd_group_ls(global, rest),
        "delete" | "rm" => cmd_group_delete(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `group` subcommand `{other}` (run `rvisor group --help`)"
        ))),
    }
}

fn parse_u16_flag(raw: &str, flag: &str) -> Result<u16, CliExit> {
    raw.parse::<u16>().map_err(|_| {
        CliExit::usage(format!(
            "invalid {flag} `{raw}`: expected integer 0..=65535"
        ))
    })
}

pub(crate) fn parse_group_create_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<CreateJobGroupRequest>, CliExit> {
    let mut name: Option<String> = None;
    let mut world_size: Option<u16> = None;
    let mut placement = GroupPlacementMode::Gang;
    let mut locality = GroupLocality::None;
    let mut anti_affinity_host = false;
    let mut fate_sharing = GroupFateSharing::Independent;
    let mut master_port: Option<u16> = None;
    let mut request_id = None;

    let mut gpu_affinity_set = false;
    let mut gpu_affinity = GpuAffinitySpec::default();

    let mut sandbox = CreateSandboxRequest::new();
    let mut any_constraints = false;
    let mut gpu = None;
    let mut vcpus_millis: Option<u32> = None;
    let mut ram_mib: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("group");
                return Ok(None);
            }
            "--world-size" => {
                let raw = next_value(args, &mut i, "--world-size")?;
                world_size = Some(parse_u16_flag(&raw, "--world-size")?);
            }
            "--image" => {
                sandbox.image = Some(next_value(args, &mut i, "--image")?);
            }
            "--placement" => {
                let raw = next_value(args, &mut i, "--placement")?;
                placement = GroupPlacementMode::parse(&raw).map_err(|_| {
                    CliExit::usage(format!(
                        "invalid --placement `{raw}`: expected `gang` or `independent`"
                    ))
                })?;
            }
            "--locality" => {
                let raw = next_value(args, &mut i, "--locality")?;
                locality = GroupLocality::parse(&raw).map_err(|_| {
                    CliExit::usage(format!(
                        "invalid --locality `{raw}`: expected `none`, `same_host`, `same_az`, or `spread`"
                    ))
                })?;
            }
            "--anti-affinity-host" => {
                anti_affinity_host = true;
            }
            "--fate-sharing" => {
                let raw = next_value(args, &mut i, "--fate-sharing")?;
                fate_sharing = GroupFateSharing::parse(&raw).map_err(|_| {
                    CliExit::usage(format!(
                        "invalid --fate-sharing `{raw}`: expected `independent`, `terminate_group`, or `checkpoint_restart`"
                    ))
                })?;
            }
            "--gpu" => {
                let raw = next_value(args, &mut i, "--gpu")?;
                gpu = Some(parse_gpu_spec(&raw)?);
                any_constraints = true;
            }
            "--gpu-interconnect" => {
                let raw = next_value(args, &mut i, "--gpu-interconnect")?;
                gpu_affinity.min_interconnect = GpuInterconnectTier::parse(&raw).map_err(|_| {
                    CliExit::usage(format!(
                        "invalid --gpu-interconnect `{raw}`: expected `none`, `pcie`, `nvlink`, `nvswitch`, or `nvlink_fabric`"
                    ))
                })?;
                gpu_affinity_set = true;
            }
            "--gpu-same-az" => {
                gpu_affinity.require_same_az = true;
                gpu_affinity_set = true;
            }
            "--gpu-same-fabric" => {
                gpu_affinity.require_same_nvlink_fabric = true;
                gpu_affinity_set = true;
            }
            "--gpu-single-island" => {
                gpu_affinity.require_single_nvlink_island = true;
                gpu_affinity_set = true;
            }
            "--gpu-min-links" => {
                let raw = next_value(args, &mut i, "--gpu-min-links")?;
                gpu_affinity.min_nvlink_links_per_gpu = parse_u16_flag(&raw, "--gpu-min-links")?;
                gpu_affinity_set = true;
            }
            "--master-port" => {
                let raw = next_value(args, &mut i, "--master-port")?;
                master_port = Some(parse_u16_flag(&raw, "--master-port")?);
            }
            "--regions" => {
                let raw = next_value(args, &mut i, "--regions")?;
                sandbox.regions = parse_regions_csv(&raw)?;
            }
            "--region-fallback" => {
                sandbox.region_fallback = Some(true);
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                sandbox.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--vcpus" => {
                let raw = next_value(args, &mut i, "--vcpus")?;
                vcpus_millis = Some(parse_vcpus_millis(&raw, "--vcpus")?);
                any_constraints = true;
            }
            "--ram-mib" => {
                let raw = next_value(args, &mut i, "--ram-mib")?;
                ram_mib = Some(parse_u64(&raw, "--ram-mib")?);
                any_constraints = true;
            }
            "--request-id" => {
                let raw = next_value(args, &mut i, "--request-id")?;
                request_id = Some(parse_request_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--" => {
                let cmd: Vec<String> = args[i + 1..].to_vec();
                if !cmd.is_empty() {
                    sandbox.command = Some(cmd);
                }
                break;
            }
            arg if !arg.starts_with('-') && name.is_none() => {
                name = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `group create`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let name = name.ok_or_else(|| CliExit::usage("`group create` requires <NAME>"))?;
    let world_size =
        world_size.ok_or_else(|| CliExit::usage("`group create` requires --world-size <N>"))?;
    if sandbox.image.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return Err(CliExit::usage("`group create` requires --image <REF>"));
    }

    if !sandbox.regions.is_empty() {
        validate_regions(&sandbox.regions).map_err(CliExit::from_sdk)?;
    }

    if any_constraints {
        let mut c = SchedulingConstraints {
            gpu,
            ..SchedulingConstraints::default()
        };
        if let Some(m) = vcpus_millis {
            c.vcpus_millis = ResourceRange::fixed(m);
        }
        if let Some(r) = ram_mib {
            c.ram_mib = ResourceRange::fixed(r);
        }
        sandbox.constraints = Some(c);
    }

    let mut req = CreateJobGroupRequest::new(name, world_size, sandbox)
        .with_placement(placement)
        .with_locality(locality)
        .with_anti_affinity_host(anti_affinity_host)
        .with_fate_sharing(fate_sharing);
    if gpu_affinity_set {
        req = req.with_gpu_affinity(gpu_affinity);
    }
    if let Some(port) = master_port {
        req = req.with_master_port(port);
    }
    if let Some(rid) = request_id {
        req = req.with_request_id(rid);
    }
    req.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(req))
}

fn cmd_group_create(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(req) = parse_group_create_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let info = client.create_job_group(&req).map_err(CliExit::from_sdk)?;
    print_group(&info, global.json);
    Ok(EXIT_OK)
}

fn cmd_group_get(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut group_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("group");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') && group_id.is_none() => {
                group_id = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `group get`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let id = group_id.ok_or_else(|| CliExit::usage("usage: rvisor group get <group_id>"))?;
    let valid_id = validate_group_id(&id).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let info = client.get_job_group(&valid_id).map_err(CliExit::from_sdk)?;
    print_group(&info, global.json);
    Ok(EXIT_OK)
}

fn cmd_group_ls(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut limit: Option<u32> = None;
    let mut cursor: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("group");
                return Ok(EXIT_OK);
            }
            "--limit" => {
                let raw = next_value(args, &mut i, "--limit")?;
                limit = Some(parse_u32(&raw, "--limit")?);
            }
            "--cursor" => {
                cursor = Some(next_value(args, &mut i, "--cursor")?);
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `group ls`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let client = global.build_client()?;
    let resp = client
        .list_job_groups(limit, cursor.as_deref())
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else if resp.items.is_empty() {
        println!("(no job groups)");
    } else {
        println!(
            "{:<26} {:<18} {:<10} {:<6} {:<12} {:<12}",
            "ID", "NAME", "STATE", "WORLD", "PLACEMENT", "REGION"
        );
        for g in &resp.items {
            let region = g.placed_region.as_deref().unwrap_or("-");
            println!(
                "{:<26} {:<18} {:<10} {:<6} {:<12} {:<12}",
                g.id,
                g.name,
                g.state,
                g.world_size,
                g.placement.as_str(),
                region
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_group_delete(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut group_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("group");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') && group_id.is_none() => {
                group_id = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `group delete`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let id = group_id.ok_or_else(|| CliExit::usage("usage: rvisor group delete <group_id>"))?;
    let valid_id = validate_group_id(&id).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client
        .delete_job_group(&valid_id)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("deleted: {} ({})", resp.id, resp.deleted);
    }
    Ok(EXIT_OK)
}

fn print_group(info: &JobGroupInfo, json: bool) {
    if json {
        println!("{}", info.to_json_string());
        return;
    }
    println!("id: {}", info.id);
    println!("name: {}", info.name);
    println!("state: {}", info.state);
    println!("world_size: {}", info.world_size);
    println!("placement: {}", info.placement.as_str());
    println!("locality: {}", info.locality.as_str());
    println!("anti_affinity_host: {}", info.anti_affinity_host);
    println!("fate_sharing: {}", info.fate_sharing.as_str());
    println!("master_addr: {}", info.master_addr);
    println!("master_port: {}", info.master_port);
    if let Some(ref region) = info.placed_region {
        println!("placed_region: {region}");
    }
    if let Some(ref aff) = info.gpu_affinity {
        println!(
            "gpu_affinity: min_interconnect={} same_az={} same_fabric={} single_island={} min_links={}",
            aff.min_interconnect.as_str(),
            aff.require_same_az,
            aff.require_same_nvlink_fabric,
            aff.require_single_nvlink_island,
            aff.min_nvlink_links_per_gpu
        );
    }
    if !info.members.is_empty() {
        println!("members:");
        for m in &info.members {
            let worker = m
                .worker_id
                .map_or_else(|| "-".to_owned(), |w| format_worker_id(w).to_string());
            let region = m.region.as_deref().unwrap_or("-");
            println!(
                "  rank={} job_id={} state={} worker={} region={} alias={}",
                m.rank, m.job_id, m.state, worker, region, m.alias
            );
        }
    }
}
