#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! A static musl guest on `SeccompTrapPlatform` runs Dict, Ring and Queue operations against
//! `rvisor-infra-data` through `/run/rvisor/data`, checking every reply; the host then reads the
//! guest's writes back from the same server.

#[path = "support/guest_harness.rs"]
mod guest_harness;

use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use guest_harness::{compile_guest, run_rvisor, systrap, temp_dir};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, ListenEndpoint, ObjectKind,
};
use rvisor_kernel_platform::SeccompTrapPlatform;

fn argv(tag: &str) -> [&str; 11] {
    [
        "/bin/data_guest",
        "file",
        "/run/rvisor/data",
        tag,
        "40",
        "16",
        "4",
        "8",
        "8",
        "16",
        "64",
    ]
}

/// `run_rvisor` on its own thread, failing if it has not returned 30 s after its own timeout
/// (the guest watchdog's kill is what is under test, so it must not be trusted to end the run).
fn run_bounded(
    platform: Arc<SeccompTrapPlatform>,
    elf: Vec<u8>,
    tag: &'static str,
    sock: PathBuf,
    timeout: Duration,
) -> Result<String, String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(run_rvisor(platform, &elf, &argv(tag), &sock, timeout));
    });
    rx.recv_timeout(timeout + Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{tag}: guest run did not end"))
}

#[test]
fn guest_runs_data_ops_through_rvisor_data_file() {
    let platform = match systrap() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let tmp = temp_dir("rvisor-wdata-guest");
    let guest = compile_guest(tmp.path()).expect("build data guest");
    let elf = std::fs::read(&guest).expect("read data guest");

    let sock = tmp.path().join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    let tag = "guest";
    let out = run_bounded(platform, elf, tag, sock.clone(), Duration::from_secs(60))
        .unwrap_or_else(|e| panic!("{tag}: {e}"));
    for line in [
        "dict_put n=40 ",
        "dict_get n=40 ",
        "dict_get_loop n=40 ",
        "ring_append msgs=64 ",
        "queue_put_get msgs=128 ",
        "DATA_GUEST_OK transport=file",
    ] {
        assert!(out.contains(line), "{tag}: missing {line:?} in:\n{out}");
    }

    let mut client = DataClient::connect_unix(&sock).expect("host client");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "guest-bench",
            format!("{tag}-dict"),
        ))
        .expect("open guest dict");
    assert!(!dict.created, "{tag}: guest dict should already exist");
    let got = client
        .dict_get(dict.object_id, &[b"k00000043"], false)
        .expect("dict_get");
    let item = got[0].as_ref().expect("guest key present");
    let mut want = vec![0u8; 64];
    want[..8].copy_from_slice(&43u64.to_le_bytes());
    for (i, b) in want.iter_mut().enumerate().skip(8) {
        *b = 43u8.wrapping_add(i as u8);
    }
    assert_eq!(item.value, want, "{tag}: host sees the guest's value");
    server.shutdown();
}

/// The server accepts and never answers, so the guest's first `read(2)` of the data file blocks.
/// It must sleep as a pipe reader does: parked, off the quiescence domain, and killable.
#[test]
fn guest_blocked_in_read_is_parked_offline_and_killable() {
    let platform = match systrap() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let tmp = temp_dir("rvisor-wdata-blocked");
    let guest = compile_guest(tmp.path()).expect("build data guest");
    let elf = std::fs::read(&guest).expect("read data guest");
    let sock = tmp.path().join("mute.sock");
    let _listener = UnixListener::bind(&sock).expect("bind mute server");

    let err = run_bounded(platform, elf, "mute", sock, Duration::from_secs(3))
        .expect_err("guest cannot finish without a reply");
    assert!(
        err.contains("interruptible wait: true, epoch advancing: true"),
        "{err}"
    );
}
