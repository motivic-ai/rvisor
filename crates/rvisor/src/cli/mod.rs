mod admin;
mod args;
mod billing;
mod console;
mod cron;
mod duration;
mod exec_handle;
mod fleet;
mod fs;
mod function;
mod group;
mod help;
mod local_cmd;
mod sandbox;
mod secret;
mod snapshot;
mod system;
mod tunnels;
mod workflow;

#[cfg(test)]
mod tests;

pub(crate) use args::retry_unavailable;
pub use args::{
    ENV_SHELL_SPEC_DIGEST, ENV_SPEC_DIGEST, EXIT_CONNECTION_LOST, EXIT_ERROR, EXIT_NOT_FOUND,
    EXIT_NOT_IMPLEMENTED, EXIT_OK, EXIT_TIMEOUT, EXIT_UNAVAILABLE, EXIT_USAGE,
};

use args::{CliExit, GlobalOpts, next_value};
use duration::parse_duration;
use help::{print_root_help, print_subcommand_help};

/// Entry point returning the process exit code.
pub fn run(args: &[String]) -> i32 {
    match dispatch(args) {
        Ok(code) => code,
        Err(exit) => {
            if let Some(msg) = exit.message {
                eprintln!("error: {msg}");
            }
            exit.code
        }
    }
}

fn dispatch(args: &[String]) -> Result<i32, CliExit> {
    let mut global = GlobalOpts::default();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_root_help();
                return Ok(EXIT_OK);
            }
            "-V" | "--version" => {
                println!("{}", system::binary_version_line());
                return Ok(EXIT_OK);
            }
            "--json" => {
                global.json = true;
                i += 1;
            }
            "--url" => {
                global.url = Some(next_value(args, &mut i, "--url")?);
                i += 1;
            }
            "--internal-url" => {
                global.internal_url = Some(next_value(args, &mut i, "--internal-url")?);
                i += 1;
            }
            "--api-key" => {
                global.api_key = Some(next_value(args, &mut i, "--api-key")?);
                i += 1;
            }
            "--request-timeout" => {
                let raw = next_value(args, &mut i, "--request-timeout")?;
                global.request_timeout = Some(parse_duration(&raw, "--request-timeout")?);
                i += 1;
            }
            arg if arg.starts_with('-') => {
                return Err(CliExit::usage(format!(
                    "unknown global option `{arg}` (run `rvisor --help`)"
                )));
            }
            _ => break,
        }
    }

    let Some(cmd) = args.get(i).map(String::as_str) else {
        print_root_help();
        return Ok(EXIT_USAGE);
    };
    let rest = &args[i + 1..];

    match cmd {
        // System & help
        "help" => {
            if let Some(sub) = rest.first().map(String::as_str) {
                print_subcommand_help(sub);
            } else {
                print_root_help();
            }
            Ok(EXIT_OK)
        }
        "health" => system::cmd_health(&mut global, rest),
        "version" => system::cmd_version(&mut global, rest),

        // Resource nouns (`rvisor <noun> <verb>`)
        "sandbox" => sandbox::cmd_sandbox(&mut global, rest),
        "fs" => fs::cmd_fs(&mut global, rest),
        "snapshot" => snapshot::cmd_snapshot_noun(&mut global, rest),
        "tunnel" => tunnels::cmd_tunnel_noun(&mut global, rest),
        "function" => function::cmd_function(&mut global, rest),
        "group" => group::cmd_group(&mut global, rest),
        "workflow" => workflow::cmd_workflow(&mut global, rest),
        "cron" => cron::cmd_cron(&mut global, rest),
        "domain" => admin::cmd_domain(&mut global, rest),
        "token" => admin::cmd_token(&mut global, rest),
        "local" => local_cmd::cmd_local(&mut global, rest),
        "worker" => fleet::cmd_worker(&mut global, rest),
        "admin" => admin::cmd_admin(&mut global, rest),
        "image" => {
            system::cmd_unimplemented("image", rest, "image management endpoints are pending")
        }
        "build" => system::cmd_unimplemented(
            "build",
            rest,
            "image build submission endpoints are pending",
        ),
        "volume" => system::cmd_unimplemented("volume", rest, "volume endpoints are pending"),
        "secret" => secret::cmd_secret(&mut global, rest),
        "billing" => billing::cmd_billing(&mut global, rest),

        // Owner-locked top-level shortcuts
        "run" => sandbox::cmd_create(&mut global, rest),
        "deploy" => system::cmd_unimplemented("deploy", rest, "app deploy is pending"),
        "serve" => system::cmd_unimplemented("serve", rest, "local app serve is pending"),
        "ps" => sandbox::cmd_ls(&mut global, rest),
        "shell" => console::cmd_shell(&mut global, rest),
        "exec" => {
            if exec_handle::is_exec_handle_subcommand(rest) {
                exec_handle::cmd_exec_handle(&mut global, rest)
            } else {
                sandbox::cmd_exec(&mut global, rest)
            }
        }
        "logs" => sandbox::cmd_logs(&mut global, rest),
        "forward" => tunnels::cmd_forward(&mut global, rest),
        "login" => system::cmd_unimplemented(
            "login",
            rest,
            "interactive login is pending; set RVISOR_API_URL and RVISOR_API_KEY",
        ),
        "logout" => system::cmd_unimplemented(
            "logout",
            rest,
            "credential store is pending; unset RVISOR_API_KEY",
        ),
        "whoami" => system::cmd_whoami(&mut global, rest),

        other => Err(CliExit::usage(format!(
            "unknown command `{other}` (run `rvisor --help`)"
        ))),
    }
}
