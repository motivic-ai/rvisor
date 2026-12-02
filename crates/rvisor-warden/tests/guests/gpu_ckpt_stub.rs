//! Static musl guest binary acting as both `/bin/init` and the scripted
//! stand-in `/usr/bin/rvisor-gpu-checkpoint` for `tests/gpu_snapshot.rs`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::thread;
use std::time::Duration;

const LOG_PATH: &str = "/tmp/helper.log";
const QUIESCE_DONE_PATH: &str = "/tmp/quiesce-done";
const RESUME_STARTED_PATH: &str = "/tmp/resume-started";

fn run_helper(sub: &str, args: &[String]) -> ! {
    if sub == "resume" {
        let _ = fs::write(RESUME_STARTED_PATH, b"1");
    }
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
    if sub == "quiesce" && code == 0 {
        let _ = fs::write(QUIESCE_DONE_PATH, b"1");
    }
    process::exit(code);
}

fn run_probe_gpu_open() -> ! {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/nvidiactl")
    {
        Ok(_) => {
            println!("OPEN_OK");
            let _ = io::stdout().flush();
            process::exit(0);
        }
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(1);
            println!("OPEN_ERR:{code}");
            let _ = io::stdout().flush();
            process::exit(code);
        }
    }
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

    if mode == "churn-gpu-fd" {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let in_window = Arc::new(AtomicBool::new(false));
        let opens = Arc::new(AtomicU64::new(0));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let stop = Arc::clone(&stop);
            let in_window = Arc::clone(&in_window);
            let opens = Arc::clone(&opens);
            workers.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/nvidiactl")
                        .is_ok()
                        && in_window.load(Ordering::Relaxed)
                    {
                        opens.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }
        while !Path::new(QUIESCE_DONE_PATH).exists() {
            thread::sleep(Duration::from_millis(1));
        }
        in_window.store(true, Ordering::Relaxed);
        while !Path::new(RESUME_STARTED_PATH).exists() {
            thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            let _ = w.join();
        }
        println!("OPENS_IN_WINDOW:{}", opens.load(Ordering::Relaxed));
        let _ = io::stdout().flush();
    }

    let mut emitted = 0usize;
    loop {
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
        Some("probe-gpu-open") => run_probe_gpu_open(),
        Some(mode) => run_init(mode),
        None => run_init("idle"),
    }
}
