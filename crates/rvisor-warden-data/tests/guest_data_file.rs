#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! A static musl guest on `SeccompTrapPlatform` runs Dict, Ring and Queue operations against
//! `rvisor-infra-data` through `/run/rvisor/data`, checking every reply; the host then reads the
//! guest's writes back from the same server.

#[path = "support/guest_harness.rs"]
mod guest_harness;

use std::sync::Arc;
use std::time::Duration;

use guest_harness::{TempDir, compile_guest, run_rvisor, systrap};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, ListenEndpoint, ObjectKind,
};
use rvisor_warden_data::{DataFile, WriteMode};

#[test]
fn guest_runs_data_ops_through_rvisor_data_file() {
    let platform = match systrap() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("skipping: {e}");
            return;
        }
    };
    let tmp = TempDir::new("rvisor-wdata-guest");
    let guest = compile_guest(&tmp.0).expect("build data guest");
    let elf = std::fs::read(&guest).expect("read data guest");

    let sock = tmp.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    for (mode, tag) in [(WriteMode::Forward, "fwd"), (WriteMode::Coalesce, "coal")] {
        let file = DataFile::new(&sock, mode);
        let argv = [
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
        ];
        let out = run_rvisor(
            Arc::clone(&platform),
            &elf,
            &argv,
            Arc::clone(&file),
            Duration::from_secs(60),
        )
        .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
        for line in [
            "dict_put n=40 ",
            "dict_get n=40 ",
            "dict_get_loop n=40 ",
            "ring_append msgs=64 ",
            "queue_put_get msgs=128 ",
            "DATA_GUEST_OK transport=file",
        ] {
            assert!(out.contains(line), "{mode:?}: missing {line:?} in:\n{out}");
        }
        assert_eq!(
            file.open_count(),
            0,
            "{mode:?}: host connection not released"
        );

        let mut client = DataClient::connect_unix(&sock).expect("host client");
        let dict = client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                "guest-bench",
                format!("{tag}-dict"),
            ))
            .expect("open guest dict");
        assert!(!dict.created, "{mode:?}: guest dict should already exist");
        let got = client
            .dict_get(dict.object_id, &[b"k00000043"], false)
            .expect("dict_get");
        let item = got[0].as_ref().expect("guest key present");
        let mut want = vec![0u8; 64];
        want[..8].copy_from_slice(&43u64.to_le_bytes());
        for (i, b) in want.iter_mut().enumerate().skip(8) {
            *b = 43u8.wrapping_add(i as u8);
        }
        assert_eq!(item.value, want, "{mode:?}: host sees the guest's value");
    }
    server.shutdown();
}
