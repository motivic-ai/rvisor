#![forbid(unsafe_code)]

//! Guest-side exec agent for Vivid microVMs (`--stdio` transport in this slice).

#[cfg(target_os = "linux")]
fn main() {
    use std::env;
    use std::io;
    use std::path::Path;
    use std::process;

    use rvisor_guest::agent::{AgentConfig, serve};
    use rvisor_guest::{BINARY_VERSION_TAG, DEFAULT_GUEST_DIR};

    const BINARY_NAME: &str = "rvisor-vivid-agent";
    const USAGE: &str = "Usage: rvisor-vivid-agent [--stdio | -V | --version | -h | --help]";

    let args: Vec<String> = env::args().skip(1).collect();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["--stdio"] => {
            let config = AgentConfig {
                events_path: Some(Path::new(DEFAULT_GUEST_DIR).join("events")),
                ..AgentConfig::default()
            };
            if let Err(err) = serve(io::stdin(), io::stdout(), config) {
                eprintln!("error: {err}");
                process::exit(1);
            }
        }
        ["-V" | "--version"] => println!("{BINARY_NAME} {BINARY_VERSION_TAG}"),
        ["-h" | "--help"] => println!("{USAGE}"),
        _ => {
            eprintln!("error: expected `--stdio`; {USAGE}");
            process::exit(2);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rvisor-vivid-agent requires a Linux guest");
    std::process::exit(1);
}
