use rvisor_sdk::{TunnelAuth, TunnelInfo, parse_job_id};

use super::args::{CliExit, EXIT_OK, GlobalOpts, try_consume_global};
use super::help::print_subcommand_help;

pub(crate) fn cmd_tunnel_noun(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("tunnel");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("tunnel");
            Ok(EXIT_OK)
        }
        "create" => cmd_tunnel(global, rest),
        "ls" | "list" => cmd_tunnels(global, rest),
        "rm" | "delete" => cmd_untunnel(global, rest),
        "rotate" => cmd_tunnel_rotate(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `tunnel` subcommand `{other}` (expected `create`, `ls`, `rm`, or `rotate`)"
        ))),
    }
}

pub(crate) fn normalize_forward_args(args: &[String]) -> Vec<String> {
    // Support `rvisor forward <job_id> <port>` or `<job_id> <local:remote>` (uses remote port).
    let mut normalized = Vec::with_capacity(args.len());
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if matches!(a.as_str(), "--url" | "--api-key" | "--request-timeout") {
            normalized.push(a.clone());
            if let Some(val) = args.get(i + 1) {
                normalized.push(val.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if !a.starts_with('-') {
            pos += 1;
            if pos == 2
                && let Some((_, remote)) = a.split_once(':')
            {
                normalized.push(remote.to_owned());
                i += 1;
                continue;
            }
        }
        normalized.push(a.clone());
        i += 1;
    }
    normalized
}

pub(crate) fn cmd_forward(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_subcommand_help("forward");
        return Ok(EXIT_OK);
    }
    let normalized = normalize_forward_args(args);
    cmd_tunnel(global, &normalized)
}

fn parse_tunnel_port_arg(raw: &str) -> Result<u16, CliExit> {
    let port = raw.parse::<u16>().map_err(|_| {
        CliExit::usage(format!(
            "invalid port `{raw}`: expected an integer in 1..=65535"
        ))
    })?;
    if port == 0 {
        return Err(CliExit::usage(
            "invalid port `0`: expected an integer in 1..=65535",
        ));
    }
    Ok(port)
}

fn format_tunnel_human(info: &TunnelInfo) -> String {
    let mut out = format!(
        "tunnel_id: {}\nport: {}\nauth: {}\ngeneration: {}\nhostname: {}\nurl: {}",
        info.tunnel_id, info.port, info.auth, info.generation, info.hostname, info.url
    );
    if let Some(ref tok) = info.token {
        out.push_str("\ntoken: ");
        out.push_str(tok.expose());
    }
    out
}

fn cmd_tunnel(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut public = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnel");
                return Ok(EXIT_OK);
            }
            "--public" => public = true,
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor tunnel create <job_id> <port> [--public]"))?;
    let port_str = port_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor tunnel create <job_id> <port> [--public]"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;
    let auth = if public {
        TunnelAuth::Public
    } else {
        TunnelAuth::Token
    };

    let client = global.build_client()?;
    let info = client
        .create_tunnel(id, port, auth)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", info.to_json_string());
    } else {
        println!("{}", format_tunnel_human(&info));
    }
    Ok(EXIT_OK)
}

fn cmd_tunnels(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut show_tokens = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnels");
                return Ok(EXIT_OK);
            }
            "--show-tokens" => show_tokens = true,
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnels`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox tunnels <job_id> [--show-tokens]"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let listing = client.list_tunnels(id).map_err(CliExit::from_sdk)?;
    if global.json {
        let json = if show_tokens {
            listing.to_json_string()
        } else {
            listing.to_json_string_redacted()
        };
        println!("{json}");
    } else if listing.tunnels.is_empty() {
        println!("(no tunnels)");
    } else if show_tokens {
        println!(
            "{:<6} {:<32} {:<8} {:<4} {:<40} TOKEN",
            "PORT", "TUNNEL_ID", "AUTH", "GEN", "URL"
        );
        for t in &listing.tunnels {
            let tok = t.token.as_ref().map_or("-", |tok| tok.expose());
            println!(
                "{:<6} {:<32} {:<8} {:<4} {:<40} {}",
                t.port, t.tunnel_id, t.auth, t.generation, t.url, tok
            );
        }
    } else {
        println!(
            "{:<6} {:<32} {:<8} {:<4} URL",
            "PORT", "TUNNEL_ID", "AUTH", "GEN"
        );
        for t in &listing.tunnels {
            println!(
                "{:<6} {:<32} {:<8} {:<4} {}",
                t.port, t.tunnel_id, t.auth, t.generation, t.url
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_untunnel(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("untunnel");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `untunnel`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `untunnel`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str =
        id_arg.ok_or_else(|| CliExit::usage("usage: rvisor sandbox untunnel <job_id> <port>"))?;
    let port_str =
        port_arg.ok_or_else(|| CliExit::usage("usage: rvisor sandbox untunnel <job_id> <port>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;

    let client = global.build_client()?;
    let resp = client
        .delete_tunnel(id, port, None)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("removed: {}", resp.removed);
    }
    Ok(EXIT_OK)
}

fn cmd_tunnel_rotate(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnel-rotate");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel-rotate`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel-rotate`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox tunnel-rotate <job_id> <port>"))?;
    let port_str = port_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox tunnel-rotate <job_id> <port>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;

    let client = global.build_client()?;
    let current = client.get_tunnel(id, port).map_err(CliExit::from_sdk)?;
    let rotated = client
        .rotate_tunnel(id, port, &current.tunnel_id, current.generation)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", rotated.to_json_string());
    } else {
        println!("{}", format_tunnel_human(&rotated));
    }
    Ok(EXIT_OK)
}
