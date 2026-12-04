#![forbid(unsafe_code)]

//! Three-column storage guest workload benchmark (`native | runsc | rvisor`).
//!
//! Run with:
//! ```sh
//! RVISOR_WARDEN_BIN=<path to rvisor-warden> \
//!   cargo bench -p rvisor-image --bench storage_runsc_bench
//! ```

use std::env;
use std::fs;

#[path = "../tests/support/storage_workload.rs"]
mod storage_workload;
use storage_workload::{
    BenchParams, Column, METRICS, RunnerKind, TempDir, compile_workload, execute_one_run, fmt_cell,
    fmt_ratio, prepare_rvim_fixture, print_run_line, probe_runsc_version, resolve_runsc_bin,
    resolve_warden_runner,
};

fn bench_storage_runsc_3col() {
    if !cfg!(target_os = "linux") {
        println!(
            "skipping Linux storage 3-column benchmark on {}",
            env::consts::OS
        );
        return;
    }

    #[cfg(debug_assertions)]
    let params = BenchParams::debug_fast();
    #[cfg(not(debug_assertions))]
    let params = BenchParams::release_full();

    let tmp = TempDir::new("bench3col");
    let compiled = compile_workload(tmp.path(), false).expect("compile static C workload");
    let fixture = prepare_rvim_fixture(
        tmp.path(),
        &compiled.bin_path,
        params.payload_bytes,
        params.etc_dirs,
        params.etc_files_per_dir,
        params.rootfs_rand_ops,
    )
    .expect("prepare RVIM fixture");

    let runsc_platform = env::var("RVISOR_RUNSC_PLATFORM").unwrap_or_else(|_| "systrap".to_owned());
    let runsc_bin = resolve_runsc_bin();
    let runsc_version = runsc_bin.as_deref().and_then(probe_runsc_version);

    let profile = if cfg!(debug_assertions) {
        "debug (scaled)"
    } else {
        "release (full)"
    };
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    println!("=== rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===");
    println!(
        "host: {}/{} ({cpus} logical CPUs) | profile: {profile} | runs: {}",
        env::consts::OS,
        env::consts::ARCH,
        params.runs
    );
    println!(
        "workload binary: static ELF via `{}` ({} bytes)",
        compiled.compiler, compiled.size_bytes
    );
    println!(
        "RVIM fixture: image_id={} ({} inodes, {} data blobs, payload={} B in {} blob file(s), nested_files={}, ingest={:.2} ms, materialize={:.2} ms)",
        fixture.image_id_hex,
        fixture.inode_count,
        fixture.blob_ref_count,
        fixture.payload_bytes,
        fixture.payload_blob_paths.len(),
        fixture.nested_files,
        fixture.ingest_ms,
        fixture.materialize_ms
    );
    println!(
        "runsc: {} (platform={})",
        runsc_version.as_deref().unwrap_or("not found"),
        runsc_platform
    );
    let warden_runner = resolve_warden_runner(&fixture);
    match &warden_runner {
        Ok(RunnerKind::RvisorWarden { platform, .. }) => {
            println!(
                "rvisor: rvisor-warden --platform {platform} --image <image_id> --blob-dir <store>"
            )
        }
        Ok(_) => unreachable!(),
        Err(reason) => println!("rvisor: not run ({reason})"),
    }
    println!(
        "columns: native runs the binary on the host against the image tree materialized to the host \
         file system; runsc runs the same binary against the same host tree (rootfs: --overlay2=none \
         -force-overlay=false, directfs to the host file system; volume: -volume=<dir>; coldstart: \
         plain `runsc do`); rvisor boots the RVIM image itself as the guest's / (ExtentFs over \
         LocalDirStore data blobs, in-memory copy-up overlay) and loads the binary from it: rootfs \
         reads come from the image and writes go to the overlay, volume runs on the warden's tmpfs \
         /tmp (no shared-volume mount yet), coldstart reads the payload from the image. Cold = the \
         host page cache of the payload's backing file evicted (native/runsc: the host file; rvisor: \
         its data blob file(s))."
    );
    println!();

    // Execute runs interleaved (`native` then `runsc` then optional `rvisor` per run index)
    // so shared-host jitter affects all columns evenly in the same run.
    let mut native_runs = Vec::with_capacity(params.runs);
    let mut runsc_runs = Vec::with_capacity(params.runs);
    let mut rvisor_runs = Vec::with_capacity(params.runs);

    let runsc_runner = runsc_bin.map(|bin| {
        let root_dir = tmp.path().join("runsc_root");
        fs::create_dir_all(&root_dir).expect("create runsc root");
        RunnerKind::Runsc {
            bin,
            root_dir,
            platform: runsc_platform.clone(),
        }
    });

    println!("--- Raw Per-Run Measurements ---");
    for r in 0..params.runs {
        let run_num = r + 1;

        let native_scratch = tmp.path().join(format!("scratch_native_{r}"));
        fs::create_dir_all(&native_scratch).expect("mkdir native scratch");
        let ns = execute_one_run(
            &RunnerKind::Native,
            &compiled.bin_path,
            &fixture,
            &native_scratch,
            &params,
        );
        print_run_line("native", run_num, params.runs, &ns);
        assert!(
            ns.gaps.is_empty(),
            "native workload run failed: {:?}",
            ns.gaps
        );
        native_runs.push(ns);

        if let Some(ref rr) = runsc_runner {
            let runsc_scratch = tmp.path().join(format!("scratch_runsc_{r}"));
            fs::create_dir_all(&runsc_scratch).expect("mkdir runsc scratch");
            let gs = execute_one_run(rr, &compiled.bin_path, &fixture, &runsc_scratch, &params);
            print_run_line("runsc", run_num, params.runs, &gs);
            runsc_runs.push(gs);
        }

        if let Ok(ref wr) = warden_runner {
            let warden_scratch = tmp.path().join(format!("scratch_rvisor_{r}"));
            fs::create_dir_all(&warden_scratch).expect("mkdir rvisor scratch");
            let rs = execute_one_run(wr, &compiled.bin_path, &fixture, &warden_scratch, &params);
            print_run_line("rvisor", run_num, params.runs, &rs);
            rvisor_runs.push(rs);
        }
    }

    let native_col = Column::Runs(native_runs);
    let runsc_col = match runsc_runner {
        Some(_) => Column::Runs(runsc_runs),
        None => Column::Empty("runsc not found in PATH".to_owned()),
    };
    let rvisor_col = match warden_runner {
        Ok(_) => Column::Runs(rvisor_runs),
        Err(reason) => Column::Empty(reason),
    };

    let runsc_hdr = match &runsc_version {
        Some(ver) => format!("runsc ({ver}, --platform={runsc_platform})"),
        None => format!("runsc (--platform={runsc_platform})"),
    };

    println!();
    println!(
        "--- 3-Column Comparison Table (median [min .. max] across {} run(s)) ---",
        params.runs
    );
    println!(
        "| Workload / Metric | native Linux | {runsc_hdr} | rvisor | runsc vs native | rvisor vs runsc |"
    );
    println!("|---|---|---|---|---|---|");
    for spec in METRICS {
        let native = native_col.values(spec.key);
        let runsc = runsc_col.values(spec.key);
        let rvisor = rvisor_col.values(spec.key);
        let mut rvisor_text = fmt_cell(&rvisor, spec);
        let mut rvisor_ratio = fmt_ratio(&rvisor, &runsc, spec);
        if rvisor.is_ok() && !spec.rvisor_note.is_empty() {
            rvisor_text.push_str(spec.rvisor_note);
            rvisor_ratio = "not the same work".to_owned();
        }
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            spec.label,
            fmt_cell(&native, spec),
            fmt_cell(&runsc, spec),
            rvisor_text,
            fmt_ratio(&runsc, &native, spec),
            rvisor_ratio,
        );
    }
}

fn main() {
    bench_storage_runsc_3col();
}
