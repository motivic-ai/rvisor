#![forbid(unsafe_code)]

//! Production CLI entry point for `rvisor-infra-autoscaler`.

use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_infra_autoscaler::daemon::{
    AutoscalerDaemonHandle, CliAction, parse_args_from, usage_text,
};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let config = match parse_args_from(&args) {
        Ok(CliAction::Help) => {
            println!("{}", usage_text());
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Version) => {
            println!(
                "rvisor-infra-autoscaler {}",
                rvisor_protocol::BINARY_VERSION_TAG
            );
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::Run(cfg)) => *cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    if let Err(err) = register_shutdown_signals(&stop) {
        eprintln!("warning: failed to register OS signal handlers: {err}");
    }

    let handle = match AutoscalerDaemonHandle::start_with_stop(config, Arc::clone(&stop)) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("error: failed to start rvisor-infra-autoscaler: {err}");
            return ExitCode::from(1);
        }
    };

    if let Err(err) = handle.join() {
        eprintln!("error: rvisor-infra-autoscaler exited with error: {err}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

#[cfg(unix)]
fn register_shutdown_signals(stop: &Arc<AtomicBool>) -> std::io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};

    for sig in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn register_shutdown_signals(_stop: &Arc<AtomicBool>) -> std::io::Result<()> {
    Ok(())
}
