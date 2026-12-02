#![forbid(unsafe_code)]

//! Guest-side exec agent for Vivid microVMs.

#[cfg(target_os = "linux")]
fn main() {
    use std::env;
    use std::io;
    use std::path::Path;
    use std::process;

    use rvisor_guest::agent::{AgentConfig, serve, serve_channel};
    use rvisor_guest::{BINARY_VERSION_TAG, DEFAULT_GUEST_DIR};

    const USAGE: &str =
        "Usage: rvisor-vivid-agent [--stdio | --channel <path> | -V | --version | -h | --help]";

    let args: Vec<_> = env::args_os().skip(1).collect();
    let config = AgentConfig {
        events_path: Some(Path::new(DEFAULT_GUEST_DIR).join("events")),
        ..AgentConfig::default()
    };
    match args.as_slice() {
        [] if process::id() == 1 => rvisor_guest::vivid_init::run(config),
        [flag] if flag == "--stdio" => {
            if let Err(err) = serve(io::stdin(), io::stdout(), config) {
                eprintln!("error: {err}");
                process::exit(1);
            }
        }
        [flag, path] if flag == "--channel" => {
            let path = Path::new(path);
            if let Err(err) = serve_channel(path, config) {
                eprintln!("error: {}: {err}", path.display());
                process::exit(1);
            }
        }
        [flag] if flag == "-V" || flag == "--version" => {
            println!("rvisor-vivid-agent {BINARY_VERSION_TAG}");
        }
        [flag] if flag == "-h" || flag == "--help" => {
            println!("{USAGE}");
        }
        _ => {
            eprintln!("{USAGE}");
            process::exit(2);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-vivid-agent requires a Linux guest");
    std::process::exit(1);
}
