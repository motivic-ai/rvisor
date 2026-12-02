#![forbid(unsafe_code)]

//! Guest-side exec agent for Vivid microVMs.

#[cfg(target_os = "linux")]
fn serve_channel(
    path: &std::path::Path,
    config: rvisor_guest::agent::AgentConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::fs::{File, OpenOptions};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    use rustix::io::Errno;
    use rustix::termios::{InputModes, OptionalActions, tcgetattr, tcsetattr};

    let kind = path.metadata()?.file_type();
    let file = if kind.is_socket() {
        File::from(OwnedFd::from(UnixStream::connect(path)?))
    } else if kind.is_char_device() {
        // The path can change between the check and the open: serve only what was opened.
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err("not a character device or a socket".into());
        }
        file
    } else {
        return Err("not a character device or a socket".into());
    };
    match tcgetattr(&file) {
        Ok(mut attrs) => {
            attrs.make_raw();
            attrs
                .input_modes
                .remove(InputModes::IXOFF | InputModes::IXANY);
            tcsetattr(&file, OptionalActions::Now, &attrs)?;
        }
        Err(Errno::NOTTY) => {}
        Err(err) => return Err(err.into()),
    }
    let writer = file.try_clone()?;
    eprintln!("serving on {}", path.display());
    Ok(rvisor_guest::agent::serve(file, writer, config)?)
}

#[cfg(target_os = "linux")]
fn main() {
    use std::env;
    use std::io;
    use std::path::Path;
    use std::process;

    use rvisor_guest::agent::{AgentConfig, serve};
    use rvisor_guest::{BINARY_VERSION_TAG, DEFAULT_GUEST_DIR};

    const USAGE: &str =
        "Usage: rvisor-vivid-agent [--stdio | --channel <path> | -V | --version | -h | --help]";

    let args: Vec<_> = env::args_os().skip(1).collect();
    let config = AgentConfig {
        events_path: Some(Path::new(DEFAULT_GUEST_DIR).join("events")),
        ..AgentConfig::default()
    };
    match args.as_slice() {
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
