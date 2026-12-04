#![forbid(unsafe_code)]

//! Smoke test for the Linux static ELF storage workload harness.
//!
//! The full 3-column (`native | runsc | rvisor`) release benchmark lives in
//! `benches/storage_runsc_bench.rs` (`cargo bench -p rvisor-image --bench storage_runsc_bench`).

use std::env;
use std::fs;

#[path = "support/storage_workload.rs"]
mod storage_workload;
use storage_workload::{
    BenchParams, METRICS, RunnerKind, TempDir, compile_workload, execute_one_run,
    prepare_rvim_fixture,
};

#[test]
fn storage_workload_binary_compiles_and_smoke_passes_native() {
    if !cfg!(target_os = "linux") {
        eprintln!(
            "skipping Linux static ELF storage workload smoke test on {}",
            env::consts::OS
        );
        return;
    }

    let tmp = TempDir::new("smoke");
    let compiled = compile_workload(tmp.path(), true).expect("compile C workload");
    assert!(compiled.size_bytes > 0, "compiled binary must be non-empty");

    let params = BenchParams::smoke();
    let fixture = prepare_rvim_fixture(
        tmp.path(),
        &compiled.bin_path,
        params.payload_bytes,
        params.etc_dirs,
        params.etc_files_per_dir,
        params.rootfs_rand_ops,
    )
    .expect("prepare RVIM fixture");
    assert!(!fixture.payload_blob_paths.is_empty());
    assert!(fixture.payload_blob_paths.iter().all(|p| p.is_file()));

    let run_dir = tmp.path().join("run_native_smoke");
    fs::create_dir_all(&run_dir).expect("create run dir");
    let sample = execute_one_run(
        &RunnerKind::Native,
        &compiled.bin_path,
        &fixture,
        &run_dir,
        &params,
    );

    assert!(sample.gaps.is_empty(), "native gaps: {:?}", sample.gaps);
    for spec in METRICS {
        let v = sample.get(spec.key);
        assert!(v > 0.0 && v.is_finite(), "{} = {v}", spec.key);
    }
}
