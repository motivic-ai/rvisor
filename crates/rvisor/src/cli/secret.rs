use std::fs;
use std::io::{self, Read};

use rvisor_sdk::{
    ListSecretsQuery, PutSecretRequest, SecretListResponse, SecretMetadata, validate_secret_name,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SecretValueSource {
    Inline(String),
    Stdin,
    File(String),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedSecretSet {
    pub(crate) name: String,
    pub(crate) value_source: SecretValueSource,
    pub(crate) description: Option<String>,
    pub(crate) allowed_hosts: Vec<String>,
}

pub(crate) fn parse_secret_set_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedSecretSet>, CliExit> {
    let mut name: Option<String> = None;
    let mut value_source: Option<SecretValueSource> = None;
    let mut description: Option<String> = None;
    let mut allowed_hosts: Vec<String> = Vec::new();
    let mut i = 0;

    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("secret");
            return Ok(None);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--value" => {
                if value_source.is_some() {
                    return Err(CliExit::usage(
                        "specify only one of `--value`, `--value-stdin`, or `--value-file`",
                    ));
                }
                let val = next_value(args, &mut i, "--value")?;
                value_source = Some(SecretValueSource::Inline(val));
            }
            "--value-stdin" => {
                if value_source.is_some() {
                    return Err(CliExit::usage(
                        "specify only one of `--value`, `--value-stdin`, or `--value-file`",
                    ));
                }
                value_source = Some(SecretValueSource::Stdin);
            }
            "--value-file" => {
                if value_source.is_some() {
                    return Err(CliExit::usage(
                        "specify only one of `--value`, `--value-stdin`, or `--value-file`",
                    ));
                }
                let path = next_value(args, &mut i, "--value-file")?;
                value_source = Some(SecretValueSource::File(path));
            }
            "--description" => {
                description = Some(next_value(args, &mut i, "--description")?);
            }
            "--allowed-host" => {
                let raw = next_value(args, &mut i, "--allowed-host")?;
                for host in raw.split(',') {
                    if host.is_empty() {
                        return Err(CliExit::usage("`--allowed-host` contains an empty host"));
                    }
                    allowed_hosts.push(host.to_owned());
                }
            }
            arg if !arg.starts_with('-') && name.is_none() => {
                name = Some(arg.to_owned());
            }
            other => {
                return Err(CliExit::usage(format!(
                    "unexpected argument for `secret set`: `{other}`"
                )));
            }
        }
        i += 1;
    }

    let name = name.ok_or_else(|| CliExit::usage("`secret set` requires <NAME>"))?;
    validate_secret_name(&name).map_err(CliExit::from_sdk)?;
    let value_source = value_source.ok_or_else(|| {
        CliExit::usage(
            "`secret set` requires one of `--value <VAL>`, `--value-stdin`, or `--value-file <PATH>`",
        )
    })?;
    Ok(Some(ParsedSecretSet {
        name,
        value_source,
        description,
        allowed_hosts,
    }))
}

fn read_secret_value(source: &SecretValueSource) -> Result<String, CliExit> {
    let raw = match source {
        SecretValueSource::Inline(v) => v.clone(),
        SecretValueSource::Stdin => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| CliExit::err(format!("failed to read secret from stdin: {e}")))?;
            buf.trim_end_matches(['\r', '\n']).to_owned()
        }
        SecretValueSource::File(path) => {
            let content = fs::read_to_string(path)
                .map_err(|e| CliExit::err(format!("failed to read secret file `{path}`: {e}")))?;
            content.trim_end_matches(['\r', '\n']).to_owned()
        }
    };
    if raw.is_empty() {
        return Err(CliExit::usage("secret value must not be empty"));
    }
    Ok(raw)
}

pub(crate) fn cmd_secret(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("secret");
        return Ok(EXIT_USAGE);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_subcommand_help("secret");
        return Ok(EXIT_OK);
    }
    let rest = &args[1..];
    match sub {
        "set" | "put" => {
            let Some(parsed) = parse_secret_set_args(global, rest)? else {
                return Ok(EXIT_OK);
            };
            let value = read_secret_value(&parsed.value_source)?;
            let mut req = PutSecretRequest::new(value);
            if let Some(desc) = parsed.description {
                req = req.with_description(desc);
            }
            if !parsed.allowed_hosts.is_empty() {
                req = req.with_allowed_hosts(parsed.allowed_hosts);
            }
            let client = global.build_client()?;
            let meta = client
                .put_secret(&parsed.name, &req)
                .map_err(CliExit::from_sdk)?;
            print_secret_metadata(&meta, global.json);
            Ok(EXIT_OK)
        }
        "get" => {
            let mut name: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("secret");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if !rest[i].starts_with('-') && name.is_none() {
                    name = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `secret get`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`secret get` requires <NAME>"))?;
            validate_secret_name(&name).map_err(CliExit::from_sdk)?;
            let client = global.build_client()?;
            let meta = client.get_secret(&name).map_err(CliExit::from_sdk)?;
            print_secret_metadata(&meta, global.json);
            Ok(EXIT_OK)
        }
        "ls" | "list" => {
            let mut query = ListSecretsQuery::new();
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("secret");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--cursor" => {
                        query.cursor = Some(next_value(rest, &mut i, "--cursor")?);
                    }
                    "--limit" => {
                        let raw = next_value(rest, &mut i, "--limit")?;
                        let v = parse_u64(&raw, "--limit")?;
                        query.limit =
                            Some(u32::try_from(v).map_err(|_| {
                                CliExit::usage(format!("`--limit {raw}` too large"))
                            })?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `secret ls`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let list = client.list_secrets(&query).map_err(CliExit::from_sdk)?;
            print_secret_list(&list, global.json);
            Ok(EXIT_OK)
        }
        "delete" | "rm" => {
            let mut name: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("secret");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if !rest[i].starts_with('-') && name.is_none() {
                    name = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `secret {sub}`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`secret delete` requires <NAME>"))?;
            validate_secret_name(&name).map_err(CliExit::from_sdk)?;
            let client = global.build_client()?;
            let resp = client.delete_secret(&name).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("deleted secret {}", resp.id);
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `secret` subcommand `{other}` (expected `set`, `get`, `ls`, or `delete`)"
        ))),
    }
}

fn print_secret_metadata(meta: &SecretMetadata, json: bool) {
    if json {
        println!("{}", meta.to_json_string());
        return;
    }
    println!("name: {}", meta.name);
    println!("version: {}", meta.version);
    if let Some(ref desc) = meta.description {
        println!("description: {desc}");
    }
    if let Some(ref hosts) = meta.allowed_hosts
        && !hosts.is_empty()
    {
        println!("allowed_hosts: {}", hosts.join(","));
    }
    println!("created_unix_ms: {}", meta.created_unix_ms);
    println!("updated_unix_ms: {}", meta.updated_unix_ms);
}

fn print_secret_list(list: &SecretListResponse, json: bool) {
    if json {
        println!("{}", list.to_json_string());
        return;
    }
    if list.items.is_empty() {
        println!("(no secrets)");
        return;
    }
    println!(
        "{:<24} {:<8} {:<24} {:<16}",
        "NAME", "VERSION", "ALLOWED_HOSTS", "UPDATED_MS"
    );
    for item in &list.items {
        let hosts = item
            .allowed_hosts
            .as_ref()
            .filter(|h| !h.is_empty())
            .map_or_else(|| "-".to_owned(), |h| h.join(","));
        println!(
            "{:<24} {:<8} {:<24} {:<16}",
            item.name, item.version, hosts, item.updated_unix_ms
        );
    }
    if let Some(ref cursor) = list.next_cursor {
        println!("next_cursor: {cursor}");
    }
}

#[cfg(test)]
#[path = "secret_test.rs"]
mod tests;
