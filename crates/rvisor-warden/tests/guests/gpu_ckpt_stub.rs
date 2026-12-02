//! Static musl guest binary acting as both `/bin/init` and the scripted
//! stand-in `/usr/bin/rvisor-gpu-checkpoint` for `tests/gpu_snapshot.rs`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::thread;
use std::time::Duration;

const LOG_PATH: &str = "/tmp/helper.log";

fn run_helper(sub: &str, args: &[String]) -> ! {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(LOG_PATH)
        .expect("open helper log");
    writeln!(f, "{}", args.join(" ")).expect("write helper log");
    let _ = f.flush();

    let cfg_path = format!("/etc/ckpt-{sub}");
    let text = fs::read_to_string(&cfg_path).unwrap_or_else(|_| "0\nok: default".into());
    let mut lines = text.lines();
    let code: i32 = lines
        .next()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let msg = lines.next().unwrap_or("");
    println!("{msg}");
    let _ = io::stdout().flush();
    process::exit(code);
}

fn run_init(mode: &str) -> ! {
    let _held = if mode == "hold-gpu-fd" {
        Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/nvidiactl")
                .expect("open /dev/nvidiactl"),
        )
    } else {
        None
    };

    println!("READY");
    let _ = io::stdout().flush();

    let mut emitted = 0usize;
    loop {
        if mode == "churn-gpu-fd" {
            let _ = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/nvidiactl");
        }
        if Path::new(LOG_PATH).exists()
            && let Ok(text) = fs::read_to_string(LOG_PATH)
        {
            let lines: Vec<&str> = text.lines().collect();
            while emitted < lines.len() {
                println!("HELPER_CALL:{}", lines[emitted]);
                let _ = io::stdout().flush();
                emitted += 1;
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("quiesce") => run_helper("quiesce", &args[1..]),
        Some("resume") => run_helper("resume", &args[1..]),
        Some(mode) => run_init(mode),
        None => run_init("idle"),
    }
}
