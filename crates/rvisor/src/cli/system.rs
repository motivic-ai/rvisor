use rvisor_sdk::{BINARY_VERSION, BINARY_VERSION_TAG, VersionInfo};

use crate::json::{JsonObject, JsonValue, parse_json};

use super::args::{CliExit, EXIT_OK, GlobalOpts, try_consume_global};
use super::help::print_subcommand_help;

pub(crate) fn cmd_health(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("health");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `health`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let health = client.health().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", health.to_json_string());
    } else {
        println!("{}", health.status);
    }
    Ok(EXIT_OK)
}

pub(crate) fn binary_version_line() -> String {
    format!("rvisor {BINARY_VERSION_TAG}")
}

pub(crate) fn format_version_json(server: Option<&VersionInfo>) -> JsonValue {
    let mut cli_obj = JsonObject::new();
    cli_obj.insert(
        "pkg_version".into(),
        JsonValue::from(env!("CARGO_PKG_VERSION")),
    );
    cli_obj.insert("binary_version".into(), JsonValue::from(BINARY_VERSION));
    cli_obj.insert(
        "binary_version_tag".into(),
        JsonValue::from(BINARY_VERSION_TAG),
    );

    let mut root = JsonObject::new();
    root.insert("client".into(), JsonValue::Object(cli_obj));
    if let Some(s) = server {
        let mut srv_obj = parse_json(&s.to_json_string())
            .ok()
            .and_then(|v| match v {
                JsonValue::Object(o) => Some(o),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(ref h) = s.header_tag {
            srv_obj.insert("header_tag".into(), JsonValue::from(h.as_str()));
        }
        root.insert("server".into(), JsonValue::Object(srv_obj));
        root.insert(
            "compatible".into(),
            JsonValue::from(s.binary_version == BINARY_VERSION),
        );
    }
    JsonValue::Object(root)
}

pub(crate) fn format_version_human(server: Option<&VersionInfo>) -> String {
    let mut out = format!("client: {BINARY_VERSION_TAG} (binary_version={BINARY_VERSION})");
    if let Some(s) = server {
        out.push_str(&format!(
            "\nserver: {} (binary_version={}",
            s.binary_version_tag, s.binary_version
        ));
        if let Some(pv) = s.protocol_version {
            out.push_str(&format!(", protocol_version={pv}"));
        }
        if let Some(rv) = s.record_version {
            out.push_str(&format!(", record_version={rv}"));
        }
        out.push(')');
        if s.binary_version != BINARY_VERSION {
            out.push_str(&format!(
                "\nwarning: CLI binary version ({BINARY_VERSION_TAG}) differs from server ({})",
                s.binary_version_tag
            ));
        }
    }
    out
}

pub(crate) fn cmd_version(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut check_server = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("version");
                return Ok(EXIT_OK);
            }
            "--server" | "--remote" => check_server = true,
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `version`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let server = if check_server || global.internal_url.is_some() || global.url.is_some() {
        let admin = global.build_admin_client()?;
        Some(admin.version().map_err(CliExit::from_sdk)?)
    } else {
        None
    };

    if global.json {
        println!("{}", format_version_json(server.as_ref()).to_json_string());
    } else {
        println!("{}", format_version_human(server.as_ref()));
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_whoami(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("whoami");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `whoami`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let cfg = rvisor_sdk::ClientConfig::from_env_with_overrides(
        global.url.as_deref(),
        global.api_key.as_deref(),
    )
    .map_err(CliExit::from_sdk)?;
    let has_key = cfg.api_key.is_some();
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert("api_url".into(), JsonValue::from(cfg.base_url.as_str()));
        obj.insert("authenticated".into(), JsonValue::from(has_key));
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else {
        println!("api_url: {}", cfg.base_url);
        println!(
            "authenticated: {}",
            if has_key {
                "yes (API key configured)"
            } else {
                "no"
            }
        );
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_unimplemented(noun: &str, args: &[String], detail: &str) -> Result<i32, CliExit> {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_subcommand_help(noun);
        return Ok(EXIT_OK);
    }
    Err(CliExit::not_implemented(format!(
        "`rvisor {noun}` is not yet supported by the control plane: {detail}"
    )))
}
