//! Static musl guest binary acting as both `/bin/init` and the scripted
//! stand-in `/usr/bin/rvisor-gpu-checkpoint` for `tests/gpu_snapshot.rs`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::thread;
use std::time::Duration;

const LOG_PATH: &str = "/tmp/helper.log";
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
    match text.trim() {
        "renewed-lease" => {
            thread::sleep(Duration::from_millis(3_500));
            writeln!(f, "past-original-lease").unwrap();
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        "hang" => loop {
            thread::sleep(Duration::from_secs(1));
        },
        "stopped-broker" => {
            fs::File::open("/dev/nvidiactl").expect("open GPU control device");
            process::exit(0);
        }
        "page-in" => {
            while !Path::new("/tmp/page-in-done").exists() {
                thread::sleep(Duration::from_millis(5));
            }
            process::exit(0);
        }
        "check-events-and-fail" => {
            let events = fs::read_to_string("/run/rvisor/events")
                .unwrap_or_else(|e| format!("READ_ERR:{e}"));
            println!("EVENTS:{}", events.trim().replace('\n', ";"));
            let _ = io::stdout().flush();
            process::exit(1);
        }
        "check-events-and-succeed" => {
            let events = fs::read_to_string("/run/rvisor/events")
                .unwrap_or_else(|e| format!("READ_ERR:{e}"));
            let compact = events.trim().replace('\n', ";");
            if !events.contains("cloned 0") || !events.contains("resumed 0") {
                println!("UNEXPECTED_EVENTS:{compact}");
                let _ = io::stdout().flush();
                process::exit(1);
            }
            println!("ok: events deferred ({compact})");
            let _ = io::stdout().flush();
            process::exit(0);
        }
        _ => {}
    }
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

fn queue_gpu_fd(gpu: fs::File) {
    use std::io::IoSlice;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    #[repr(C, align(8))]
    struct Rights {
        len: u32,
        pad: u32,
        level: i32,
        kind: i32,
        fds: [i32; 2],
    }

    #[repr(C)]
    struct MsgHdr<'a> {
        name: *const u8,
        name_len: u32,
        iov: &'a IoSlice<'a>,
        iov_len: i32,
        pad1: i32,
        control: &'a Rights,
        control_len: u32,
        pad2: u32,
        flags: i32,
    }

    unsafe extern "C" {
        fn sendmsg(fd: i32, msg: &MsgHdr<'_>, flags: i32) -> isize;
        fn close(fd: i32) -> i32;
    }

    let (tx, rx) = UnixStream::pair().expect("socketpair(AF_UNIX, SOCK_STREAM)");
    let (tx, rx, gpu) = (tx.into_raw_fd(), rx.into_raw_fd(), gpu.into_raw_fd());
    let rights = Rights {
        len: size_of::<Rights>() as u32,
        pad: 0,
        level: 1, // SOL_SOCKET
        kind: 1,  // SCM_RIGHTS
        fds: [rx, gpu],
    };
    let msg = MsgHdr {
        name: std::ptr::null(),
        name_len: 0,
        iov: &IoSlice::new(b"x"),
        iov_len: 1,
        pad1: 0,
        control: &rights,
        control_len: rights.len,
        pad2: 0,
        flags: 0,
    };
    let sent = unsafe { sendmsg(tx, &msg, 0) };
    assert_eq!(
        sent,
        1,
        "sendmsg(SCM_RIGHTS): {}",
        io::Error::last_os_error()
    );
    for fd in [tx, rx, gpu] {
        assert_eq!(
            unsafe { close(fd) },
            0,
            "close({fd}): {}",
            io::Error::last_os_error()
        );
    }
}

fn run_init(mode: &str) -> ! {
    if mode == "fork-gpu-open" {
        let status = process::Command::new("/bin/init")
            .arg("child-gpu-open")
            .status()
            .expect("spawn child");
        process::exit(status.code().unwrap_or(1));
    }

    let _held = if matches!(mode, "hold-gpu-fd" | "socket-gpu-fd") {
        let gpu = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/nvidiactl")
            .expect("open /dev/nvidiactl");
        if mode == "socket-gpu-fd" {
            queue_gpu_fd(gpu);
            None
        } else {
            Some(gpu)
        }
    } else {
        None
    };

    // Each byte lies in a separate snapshot fetch unit in the saved init address space.
    const STRIDE: usize = 512 * 1024;
    let mut checkpoint = Vec::new();
    if mode == "page-in" {
        checkpoint.resize(16 * STRIDE, 0u8);
        for (i, byte) in checkpoint.iter_mut().step_by(STRIDE).enumerate() {
            *byte = (i + 1) as u8;
        }
    }

    println!("READY");
    let _ = io::stdout().flush();

    if std::env::args().nth(2).as_deref() == Some("notify-ready") {
        fs::write("/run/rvisor/ready", b"1").expect("write /run/rvisor/ready");
    }

    if mode == "child-gpu-open" {
        let _opened = fs::File::open("/dev/nvidiactl");
        println!("CHILD_OPEN_RETURNED");
        process::exit(0);
    }

    if mode == "open-after-ready" {
        fs::File::open("/dev/nvidiactl").expect("open GPU control device");
    }

    if mode == "page-in" {
        while !Path::new(RESUME_STARTED_PATH).exists() {
            thread::sleep(Duration::from_millis(5));
        }
        for (i, byte) in std::hint::black_box(&checkpoint)
            .iter()
            .step_by(STRIDE)
            .enumerate()
        {
            assert_eq!(*byte, (i + 1) as u8);
            thread::sleep(Duration::from_millis(80));
        }
        fs::write("/tmp/page-in-done", b"1").unwrap();
    }

    if mode == "churn-gpu-fd" {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let stop = Arc::new(AtomicBool::new(false));
        let opens = Arc::new(AtomicU64::new(0));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let stop = Arc::clone(&stop);
            let opens = Arc::clone(&opens);
            workers.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/nvidiactl")
                        .is_ok()
                    {
                        opens.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }
        while !Path::new(RESUME_STARTED_PATH).exists() {
            thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        for w in workers {
            let _ = w.join();
        }
        println!("OPENS:{}", opens.load(Ordering::Relaxed));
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
                if mode == "stopped-broker" && lines[emitted].starts_with("resume") {
                    fs::File::open("/dev/nvidiactl").expect("open GPU control device");
                }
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
        Some("probe-helper-log") => {
            if Path::new(LOG_PATH).exists() {
                let text = fs::read_to_string(LOG_PATH).unwrap_or_default();
                println!("HELPER_LOG_PRESENT:{}", text.trim().replace('\n', ";"));
                let _ = io::stdout().flush();
                process::exit(1);
            }
            println!("HELPER_LOG_ABSENT");
            let _ = io::stdout().flush();
            process::exit(0);
        }
        Some(mode) => run_init(mode),
        None => run_init("idle"),
    }
}
